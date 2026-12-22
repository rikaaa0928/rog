use super::{
    config::{DnsConfig, servers_with_listener},
    message,
    table::{IpDomainTable, canonical},
};
use crate::def::{RouterSet, RunConnector, UDPMeta, UDPPacket, config::Config};
use hickory_proto::{
    op::{Message, MessageType, ResponseCode},
    rr::{DNSClass, RData, Record, RecordType},
};
use lru::LruCache;
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    num::NonZeroUsize,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, Semaphore, watch},
    task::{JoinHandle, JoinSet},
    time::{Duration, timeout_at},
};
use tokio_util::sync::CancellationToken;

const MAX_NODATA_CACHE_SECS: u64 = 300;
const STALE_GRACE_SECS: u64 = 1800;
const STALE_REFRESH_GRACE_MS: u64 = 250;
const STALE_REPLY_TTL_SECS: u32 = 30;
const STALE_REFRESH_COOLDOWN_SECS: u64 = 30;
const SWR_RETRY_BASE_MS: u64 = 500;
const HEDGE_MAX_DELAY_MS: u64 = 250;
const MAX_BG_PREFETCH_TASKS: usize = 32;

pub(crate) use crate::connector::ConnectorCache;

#[derive(Clone)]
struct UpstreamTarget {
    upstream: SocketAddr,
    outbound: String,
    cfg: crate::def::config::Connector,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct ResponseCacheKey {
    domain: String,
    qtype: RecordType,
    qclass: DNSClass,
    outbound: String,
    ipv6_disabled: bool,
    recursion_desired: bool,
    has_edns: bool,
    checking_disabled: bool,
    dnssec_ok: bool,
}

#[derive(Clone)]
struct CachedResponse {
    response: Message,
    cnames: Vec<(String, u32)>,
    addresses: Vec<(IpAddr, u32)>,
    inserted_at: Instant,
    fresh_ttl: Duration,
    stale_until: Instant,
    last_accessed_at: Instant,
    refresh_cooldown_until: Option<Instant>,
}

#[derive(Clone)]
enum InflightState {
    Pending,
    Cached(CachedResponse),
    Raw(Vec<u8>),
    Failed,
}

struct InflightGuard {
    inflight: Arc<StdMutex<HashMap<ResponseCacheKey, watch::Sender<InflightState>>>>,
    key: ResponseCacheKey,
    tx: watch::Sender<InflightState>,
    completed: bool,
}

impl InflightGuard {
    fn complete(&mut self, state: InflightState) {
        self.completed = true;
        let _ = self.tx.send(state);
        let mut map = self.inflight.lock().unwrap();
        if map
            .get(&self.key)
            .is_some_and(|cur| cur.same_channel(&self.tx))
        {
            map.remove(&self.key);
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.tx.send(InflightState::Failed);
            let mut map = self.inflight.lock().unwrap();
            if map
                .get(&self.key)
                .is_some_and(|cur| cur.same_channel(&self.tx))
            {
                map.remove(&self.key);
            }
        }
    }
}

#[derive(Default)]
struct Counters {
    received: AtomicU64,
    overloaded: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    cache_hits: AtomicU64,
    stale_hits: AtomicU64,
}
pub(crate) struct DnsServer {
    socket: Arc<UdpSocket>,
    bind_addr: SocketAddr,
    cfg: DnsConfig,
    config: Config,
    router: Arc<dyn RouterSet>,
    table: Arc<IpDomainTable>,
    cache: ConnectorCache,
    response_cache: StdMutex<LruCache<ResponseCacheKey, CachedResponse>>,
    inflight: Arc<StdMutex<HashMap<ResponseCacheKey, watch::Sender<InflightState>>>>,
    prefetch_permits: Arc<Semaphore>,
    bg_shutdown: CancellationToken,
    bg_handles: StdMutex<Vec<JoinHandle<()>>>,
    counters: Counters,
}
impl DnsServer {
    #[allow(dead_code)]
    pub(crate) async fn bind(
        cfg: DnsConfig,
        config: Config,
        router: Arc<dyn RouterSet>,
        table: Arc<IpDomainTable>,
    ) -> io::Result<Arc<Self>> {
        Self::bind_with_cache(
            cfg,
            config,
            router,
            table,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .await
    }

    pub(crate) async fn bind_with_cache(
        cfg: DnsConfig,
        mut config: Config,
        router: Arc<dyn RouterSet>,
        table: Arc<IpDomainTable>,
        cache: ConnectorCache,
    ) -> io::Result<Arc<Self>> {
        config.apply_defaults();
        let bind_addr: SocketAddr = cfg
            .endpoint
            .parse()
            .map_err(|_| super::config::invalid("invalid DNS endpoint"))?;
        let sock = socket2::Socket::new(
            socket2::Domain::for_address(bind_addr),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        if bind_addr.ip().is_unspecified() {
            sock.set_reuse_address(true)?;
        }
        if bind_addr.is_ipv6() {
            let _ = sock.set_only_v6(false);
        }
        sock.set_nonblocking(true)?;
        sock.bind(&bind_addr.into())?;
        let socket = UdpSocket::from_std(sock.into())?;
        let local_addr = socket.local_addr()?;
        log::info!(
            "DNS listening on {} router {}",
            local_addr,
            cfg.router
        );
        let cache_cap = NonZeroUsize::new(cfg.mapping_capacity.clamp(256, 16384)).unwrap();
        Ok(Arc::new(Self {
            socket: Arc::new(socket),
            bind_addr: local_addr,
            cfg,
            config,
            router,
            table,
            cache,
            response_cache: StdMutex::new(LruCache::new(cache_cap)),
            inflight: Arc::new(StdMutex::new(HashMap::new())),
            prefetch_permits: Arc::new(Semaphore::new(MAX_BG_PREFETCH_TASKS)),
            bg_shutdown: CancellationToken::new(),
            bg_handles: StdMutex::new(Vec::new()),
            counters: Counters::default(),
        }))
    }
    pub(crate) async fn run(self: Arc<Self>, shutdown: CancellationToken) -> io::Result<()> {
        let permits = Arc::new(Semaphore::new(self.cfg.max_concurrent_requests));
        let mut tasks = JoinSet::new();
        let mut buffer = vec![0; 65535];
        let mut cleanup =
            tokio::time::interval(Duration::from_secs(self.cfg.mapping_cleanup_interval_secs));
        let result = loop {
            tokio::select! {
                biased;
                _=shutdown.cancelled()=>break Ok(()),
                _=cleanup.tick()=>{
                    self.table.prune_expired();
                    self.prune_response_cache();
                },
                Some(result)=tasks.join_next(), if !tasks.is_empty()=>{ if let Err(error)=result { log::warn!("DNS request task failed: {error}"); } },
                received=self.socket.recv_from(&mut buffer)=>{
                    let (len,client)=match received { Ok(v)=>v,Err(e)=>break Err(e) };
                    self.counters.received.fetch_add(1,Ordering::Relaxed);
                    let permit=match permits.clone().try_acquire_owned(){Ok(p)=>p,Err(_)=>{self.counters.overloaded.fetch_add(1,Ordering::Relaxed);continue}};
                    let data=buffer[..len].to_vec(); let server=self.clone();
                    tasks.spawn(async move { let _permit=permit; server.handle(client,data).await; });
                }
            }
        };
        self.bg_shutdown.cancel();
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        let handles = std::mem::take(&mut *self.bg_handles.lock().unwrap());
        for handle in handles {
            handle.abort();
            let _ = handle.await;
        }
        log::info!(
            "DNS stopped received={} completed={} failed={} overloaded={} cache_hits={} stale_hits={}",
            self.counters.received.load(Ordering::Relaxed),
            self.counters.completed.load(Ordering::Relaxed),
            self.counters.failed.load(Ordering::Relaxed),
            self.counters.overloaded.load(Ordering::Relaxed),
            self.counters.cache_hits.load(Ordering::Relaxed),
            self.counters.stale_hits.load(Ordering::Relaxed)
        );
        result
    }
    async fn handle(self: Arc<Self>, client: SocketAddr, data: Vec<u8>) {
        crate::util::ra_suppress::note_client_ip(client.ip());
        let query = match Message::from_vec(&data) {
            Ok(q) => q,
            Err(_) => {
                if data.len() >= 12 && data[2] & 0x80 == 0 {
                    let mut q = Message::new();
                    q.set_id(u16::from_be_bytes([data[0], data[1]]))
                        .set_recursion_desired(data[2] & 1 != 0);
                    let _ = self
                        .socket
                        .send_to(&message::error_reply(&q, ResponseCode::FormErr), client)
                        .await;
                }
                return;
            }
        };
        if query.message_type() != MessageType::Query {
            return;
        }
        if let Some(code) = message::query_error(&query) {
            let _ = self
                .socket
                .send_to(&message::error_reply(&query, code), client)
                .await;
            return;
        }
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.cfg.request_timeout_ms);
        let result = timeout_at(
            deadline,
            self.clone().forward(client, &data, &query, deadline),
        )
        .await;
        let reply = match result {
            Ok(Ok(data)) => {
                self.counters.completed.fetch_add(1, Ordering::Relaxed);
                data
            }
            error => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                log::debug!("DNS failed client={client} error={error:?}");
                message::error_reply(&query, ResponseCode::ServFail)
            }
        };
        if let Err(e) = self.socket.send_to(&reply, client).await {
            log::debug!("DNS client reply failed: {e}");
        }
    }
    fn cache_key(
        query: &Message,
        domain: &str,
        outbound_name: &str,
        ipv6_disabled: bool,
    ) -> Option<ResponseCacheKey> {
        let q = query.query()?;
        let edns = query.extensions().as_ref();
        if edns.is_some_and(|e| !e.options().as_ref().is_empty()) {
            return None;
        }
        Some(ResponseCacheKey {
            domain: domain.to_string(),
            qtype: q.query_type(),
            qclass: q.query_class(),
            outbound: outbound_name.to_string(),
            ipv6_disabled,
            recursion_desired: query.recursion_desired(),
            has_edns: edns.is_some(),
            checking_disabled: query.checking_disabled(),
            dnssec_ok: edns.is_some_and(|e| e.flags().dnssec_ok),
        })
    }
    fn cache_fresh_ttl(&self, response: &Message) -> Option<Duration> {
        if response.truncated() || response.response_code() != ResponseCode::NoError {
            return None;
        }
        let max_ttl = self.cfg.mapping_max_ttl_secs;
        if !response.answers().is_empty() {
            let min_ttl = response.answers().iter().map(|r| r.ttl()).min()?;
            if min_ttl == 0 {
                return None;
            }
            return Some(Duration::from_secs((min_ttl as u64).clamp(1, max_ttl)));
        }
        let soa_ttl = response
            .name_servers()
            .iter()
            .filter_map(|r| match r.data() {
                RData::SOA(soa) => Some(r.ttl().min(soa.minimum())),
                _ => None,
            })
            .min()?;
        if soa_ttl == 0 {
            return None;
        }
        Some(Duration::from_secs(
            (soa_ttl as u64).clamp(5, MAX_NODATA_CACHE_SECS.min(max_ttl)),
        ))
    }
    fn build_cached_reply(
        cached: &CachedResponse,
        query: &Message,
        now: Instant,
        is_stale: bool,
    ) -> Option<Vec<u8>> {
        let mut msg = cached.response.clone();
        msg.set_id(query.id());
        msg.set_recursion_desired(query.recursion_desired());
        if let Some(q) = query.query() {
            msg.take_queries();
            msg.add_query(q.clone());
        }
        let elapsed = now.saturating_duration_since(cached.inserted_at).as_secs() as u32;
        let adjust = |r: &mut Record| {
            if r.record_type() != RecordType::OPT {
                let ttl = if is_stale {
                    r.ttl().min(STALE_REPLY_TTL_SECS).max(1)
                } else {
                    r.ttl().saturating_sub(elapsed).max(1)
                };
                r.set_ttl(ttl);
            }
        };
        for r in msg.answers_mut() {
            adjust(r);
        }
        for r in msg.name_servers_mut() {
            adjust(r);
        }
        for r in msg.additionals_mut() {
            adjust(r);
        }
        if query.extensions().is_none() {
            *msg.extensions_mut() = None;
        }
        let bytes = msg.to_vec().ok()?;
        let max_payload = query
            .extensions()
            .as_ref()
            .map(|e| usize::from(e.max_payload().max(512)))
            .unwrap_or(512);
        if bytes.len() > max_payload {
            return None;
        }
        Some(bytes)
    }
    fn patch_raw_reply(mut raw: Vec<u8>, query: &Message) -> Vec<u8> {
        if raw.len() >= 12 {
            raw[0..2].copy_from_slice(&query.id().to_be_bytes());
            if query.recursion_desired() {
                raw[2] |= 1;
            } else {
                raw[2] &= !1;
            }
        }
        raw
    }
    fn prune_response_cache(&self) {
        let now = Instant::now();
        let mut cache = self.response_cache.lock().unwrap();
        let expired: Vec<_> = if self.cfg.stale_while_revalidate {
            let idle_limit = Duration::from_secs(self.cfg.cache_idle_evict_secs);
            cache
                .iter()
                .filter_map(|(k, v)| {
                    (now.saturating_duration_since(v.last_accessed_at) > idle_limit)
                        .then(|| k.clone())
                })
                .collect()
        } else {
            cache
                .iter()
                .filter_map(|(k, v)| (now > v.stale_until).then(|| k.clone()))
                .collect()
        };
        for k in expired {
            cache.pop(&k);
        }
    }
    fn track_bg_handle(&self, handle: JoinHandle<()>) {
        let mut handles = self.bg_handles.lock().unwrap();
        handles.retain(|h| !h.is_finished());
        handles.push(handle);
    }
    async fn response_disables_ipv6(
        &self,
        initial_ipv6_disabled: bool,
        cnames: &[(String, u32)],
        svcb_targets: &[String],
    ) -> bool {
        if initial_ipv6_disabled {
            return true;
        }
        for target in cnames.iter().map(|(name, _)| name).chain(svcb_targets.iter()) {
            if let Ok(decision) = self.router.route_dns(&self.cfg.router, target).await
                && self
                    .config
                    .connector
                    .iter()
                    .find(|c| c.name == decision.outbound)
                    .is_some_and(|c| !c.exit_ipv6_enabled())
            {
                return true;
            }
        }
        false
    }

    async fn finalize_upstream_response(
        &self,
        initial_ipv6_disabled: bool,
        query: &Message,
        mut raw_data: Vec<u8>,
        mut response: Message,
    ) -> (
        Vec<u8>,
        Message,
        Vec<(String, u32)>,
        Vec<(IpAddr, u32)>,
        Option<Duration>,
    ) {
        let cnames = message::cname_chain(query, &response);
        let svcb_targets = message::svcb_target_names(query, &response);
        let mut fresh_ttl = self.cache_fresh_ttl(&response);
        if self
            .response_disables_ipv6(initial_ipv6_disabled, &cnames, &svcb_targets)
            .await
            && message::strip_ipv6_from_message(query, &mut response)
        {
            if let Ok(encoded) = response.to_vec() {
                raw_data = encoded;
            }
            if fresh_ttl.is_none() {
                fresh_ttl = self.cache_fresh_ttl(&response);
            }
        } else {
            fresh_ttl = self.cache_fresh_ttl(&response);
        }
        let addresses = message::addresses(query, &response);
        (raw_data, response, cnames, addresses, fresh_ttl)
    }

    async fn learn_records(
        &self,
        client: SocketAddr,
        domain: &str,
        cnames: &[(String, u32)],
        addresses: &[(IpAddr, u32)],
        received: Instant,
    ) {
        for (cname_target, cname_ttl) in cnames {
            let table_ttl = if *cname_ttl > 0 {
                (*cname_ttl).max(3600)
            } else {
                0
            };
            self.table.record_cname(
                &self.cfg.router,
                client.ip(),
                cname_target,
                domain,
                table_ttl,
                received,
            );
        }
        for &(ip, ttl) in addresses {
            let table_ttl = if ttl > 0 { ttl.max(3600) } else { 0 };
            self.table
                .record(&self.cfg.router, client.ip(), ip, domain, table_ttl, received);
            if table_ttl > 0 {
                let ebpf_ttl = (table_ttl / 2).max(60);
                self.router.sync_ebpf_direct_ip(
                    &self.cfg.router,
                    ip,
                    Duration::from_secs(u64::from(ebpf_ttl)),
                );
            }
        }
    }
    async fn get_connector(
        &self,
        outbound_name: &str,
        cfg: &crate::def::config::Connector,
    ) -> io::Result<Arc<Box<dyn RunConnector>>> {
        crate::connector::get_or_create(&self.cache, outbound_name, cfg).await
    }
    async fn resolve_upstream_targets(
        &self,
        chosen: &[String],
    ) -> io::Result<(Vec<UpstreamTarget>, bool)> {
        let upstreams = servers_with_listener(chosen, Some(self.bind_addr))?;
        if upstreams.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no DNS upstream configured",
            ));
        }
        let mut targets = Vec::with_capacity(upstreams.len());
        let mut saw_block = false;
        for upstream in upstreams {
            let outbound = self
                .router
                .route(
                    "",
                    &self.cfg.router,
                    &crate::util::RunAddr {
                        addr: upstream.ip().to_string(),
                        port: upstream.port(),
                        udp: true,
                    },
                )
                .await;
            let conn_cfg = self
                .config
                .connector
                .iter()
                .find(|c| c.name == outbound)
                .ok_or_else(|| {
                    io::Error::other(format!("DNS server connector '{outbound}' not found"))
                })?;
            if conn_cfg.proto == "block" {
                saw_block = true;
                continue;
            }
            targets.push(UpstreamTarget {
                upstream,
                outbound,
                cfg: conn_cfg.clone(),
            });
        }
        Ok((targets, saw_block))
    }
    fn route_scope_key(targets: &[UpstreamTarget]) -> String {
        targets
            .iter()
            .map(|t| format!("{}@{}", t.upstream, t.outbound))
            .collect::<Vec<_>>()
            .join(",")
    }
    async fn query_upstreams_hedged(
        self: &Arc<Self>,
        targets: &[UpstreamTarget],
        client: SocketAddr,
        bytes: &[u8],
        query: &Message,
        deadline: tokio::time::Instant,
    ) -> io::Result<(Vec<u8>, Message)> {
        if targets.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no DNS upstream configured",
            ));
        }
        let norm_client = SocketAddr::new(super::table::normalize(client.ip()), client.port());
        let hedge_delay =
            Duration::from_millis((self.cfg.upstream_timeout_ms / 4).clamp(1, HEDGE_MAX_DELAY_MS));
        let upstream_timeout = Duration::from_millis(self.cfg.upstream_timeout_ms);

        let mut tasks = JoinSet::new();
        let mut next_idx = 0usize;
        let spawn_attempt = |tasks: &mut JoinSet<io::Result<(Vec<u8>, Message)>>,
                             target: UpstreamTarget| {
            let server = self.clone();
            let bytes = bytes.to_vec();
            let query = query.clone();
            let attempt_deadline = (tokio::time::Instant::now() + upstream_timeout).min(deadline);
            tasks.spawn(async move {
                let (mut reader, writer) = match timeout_at(attempt_deadline, async {
                    let connector = server.get_connector(&target.outbound, &target.cfg).await?;
                    connector
                        .udp_tunnel(norm_client.to_string())
                        .await?
                        .ok_or_else(|| io::Error::other("DNS connector has no UDP tunnel"))
                })
                .await
                {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "DNS upstream {} via {} timed out",
                                target.upstream, target.outbound
                            ),
                        ));
                    }
                };
                let io_fut = async {
                    let _writer = writer;
                    _writer
                        .write(UDPPacket {
                            meta: UDPMeta {
                                src_addr: norm_client.ip().to_string(),
                                src_port: norm_client.port(),
                                dst_addr: target.upstream.ip().to_string(),
                                dst_port: target.upstream.port(),
                            },
                            data: bytes,
                        })
                        .await?;
                    loop {
                        let packet = reader.read().await?;
                        if packet.meta.dst_addr.parse::<IpAddr>().ok() != Some(target.upstream.ip())
                            || packet.meta.dst_port != target.upstream.port()
                        {
                            continue;
                        }
                        if packet.data.len() > 65535 {
                            continue;
                        }
                        let response = match Message::from_vec(&packet.data) {
                            Ok(r) => r,
                            Err(_) => continue,
                        };
                        if !message::valid_response(&query, &response) {
                            continue;
                        }
                        if !response.truncated()
                            && matches!(
                                response.response_code(),
                                ResponseCode::ServFail | ResponseCode::Refused
                            )
                        {
                            return Err(io::Error::other("DNS upstream failed"));
                        }
                        return Ok((packet.data, response));
                    }
                };
                match timeout_at(attempt_deadline, io_fut).await {
                    Ok(res) => res,
                    Err(_) => {
                        if upstream_timeout >= Duration::from_millis(500) {
                            reader.note_timeout();
                        }
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "DNS upstream {} via {} timed out",
                                target.upstream, target.outbound
                            ),
                        ))
                    }
                }
            });
        };

        spawn_attempt(&mut tasks, targets[next_idx].clone());
        next_idx += 1;
        let mut next_hedge_at = tokio::time::Instant::now() + hedge_delay;

        loop {
            if next_idx < targets.len() {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    // Deadline reached; wait on already-spawned tasks or abort below
                    while let Some(res) = tasks.join_next().await {
                        if let Ok(Ok(ok)) = res {
                            return Ok(ok);
                        }
                    }
                    break;
                }
                let sleep_until = next_hedge_at.min(deadline);
                tokio::select! {
                    biased;
                    joined = tasks.join_next(), if !tasks.is_empty() => {
                        match joined {
                            Some(Ok(Ok(ok))) => return Ok(ok),
                            Some(Ok(Err(e))) => {
                                log::debug!("DNS upstream attempt failed early: {e}");
                                spawn_attempt(&mut tasks, targets[next_idx].clone());
                                next_idx += 1;
                                next_hedge_at = tokio::time::Instant::now() + hedge_delay;
                            }
                            Some(Err(e)) => {
                                log::debug!("DNS upstream task join error: {e}");
                                spawn_attempt(&mut tasks, targets[next_idx].clone());
                                next_idx += 1;
                                next_hedge_at = tokio::time::Instant::now() + hedge_delay;
                            }
                            None => {}
                        }
                    }
                    _ = tokio::time::sleep_until(sleep_until) => {
                        if tokio::time::Instant::now() >= deadline {
                            break;
                        }
                        spawn_attempt(&mut tasks, targets[next_idx].clone());
                        next_idx += 1;
                        next_hedge_at = tokio::time::Instant::now() + hedge_delay;
                    }
                }
            } else {
                match tasks.join_next().await {
                    Some(Ok(Ok(ok))) => return Ok(ok),
                    Some(Ok(Err(e))) => {
                        log::debug!("DNS upstream attempt failed: {e}");
                    }
                    Some(Err(e)) => {
                        log::debug!("DNS upstream task join error: {e}");
                    }
                    None => break,
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "all DNS upstreams failed",
        ))
    }
    #[allow(clippy::too_many_arguments)]
    fn spawn_singleflight_leader(
        self: &Arc<Self>,
        key: ResponseCacheKey,
        targets: Vec<UpstreamTarget>,
        client: SocketAddr,
        bytes: Vec<u8>,
        query: Message,
    ) -> watch::Receiver<InflightState> {
        let (tx, rx) = watch::channel(InflightState::Pending);
        {
            let mut map = self.inflight.lock().unwrap();
            if let Some(existing) = map.get(&key) {
                return existing.subscribe();
            }
            map.insert(key.clone(), tx.clone());
        }
        let server = self.clone();
        let inflight = self.inflight.clone();
        let shutdown = self.bg_shutdown.clone();
        let handle = tokio::spawn(async move {
            let mut guard = InflightGuard {
                inflight,
                key: key.clone(),
                tx,
                completed: false,
            };
            let leader_deadline =
                tokio::time::Instant::now() + Duration::from_millis(server.cfg.request_timeout_ms);
            let res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                res = server.query_upstreams_hedged(
                    &targets,
                    client,
                    &bytes,
                    &query,
                    leader_deadline,
                ) => res,
            };
            match res {
                Ok((raw_data, response)) => {
                    let (raw_data, response, cnames, addresses, fresh_ttl) = server
                        .finalize_upstream_response(
                            key.ipv6_disabled,
                            &query,
                            raw_data,
                            response,
                        )
                        .await;
                    if let Some(fresh_ttl) = fresh_ttl {
                        let now = Instant::now();
                        let stale_until = now
                            + fresh_ttl
                            + Duration::from_secs(STALE_GRACE_SECS);
                        let cached = CachedResponse {
                            response,
                            cnames,
                            addresses,
                            inserted_at: now,
                            fresh_ttl,
                            stale_until,
                            last_accessed_at: now,
                            refresh_cooldown_until: None,
                        };
                        server.response_cache.lock().unwrap().put(key, cached.clone());
                        guard.complete(InflightState::Cached(cached));
                    } else {
                        guard.complete(InflightState::Raw(raw_data));
                    }
                }
                Err(_) => {
                    guard.complete(InflightState::Failed);
                }
            }
        });
        self.track_bg_handle(handle);
        rx
    }
    #[allow(clippy::too_many_arguments)]
    fn maybe_spawn_prefetch(
        self: &Arc<Self>,
        key: ResponseCacheKey,
        targets: Vec<UpstreamTarget>,
        client: SocketAddr,
        bytes: Vec<u8>,
        query: Message,
    ) {
        if self.inflight.lock().unwrap().contains_key(&key) {
            return;
        }
        let Ok(permit) = self.prefetch_permits.clone().try_acquire_owned() else {
            return;
        };
        let mut rx = self.spawn_singleflight_leader(key, targets, client, bytes, query);
        let shutdown = self.bg_shutdown.clone();
        let handle = tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {},
                _ = rx.wait_for(|v| !matches!(v, InflightState::Pending)) => {},
            }
        });
        self.track_bg_handle(handle);
    }
    #[allow(clippy::too_many_arguments)]
    fn spawn_swr_refresh(
        self: &Arc<Self>,
        key: ResponseCacheKey,
        domain: String,
        targets: Vec<UpstreamTarget>,
        client: SocketAddr,
        bytes: Vec<u8>,
        query: Message,
    ) {
        let (tx, _rx) = watch::channel(InflightState::Pending);
        {
            let mut map = self.inflight.lock().unwrap();
            if map.contains_key(&key) {
                return;
            }
            let Ok(permit) = self.prefetch_permits.clone().try_acquire_owned() else {
                return;
            };
            map.insert(key.clone(), tx.clone());
            let server = self.clone();
            let inflight = self.inflight.clone();
            let shutdown = self.bg_shutdown.clone();
            let handle = tokio::spawn(async move {
                let _permit = permit;
                let mut guard = InflightGuard {
                    inflight,
                    key: key.clone(),
                    tx,
                    completed: false,
                };
                let total_attempts = 1 + server.cfg.cache_refresh_retries;
                let mut refreshed: Option<CachedResponse> = None;
                for attempt in 0..total_attempts {
                    if attempt > 0 {
                        let backoff_ms =
                            SWR_RETRY_BASE_MS.saturating_mul(1u64 << (attempt - 1).min(4));
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {},
                        }
                    }
                    let attempt_deadline = tokio::time::Instant::now()
                        + Duration::from_millis(server.cfg.request_timeout_ms);
                    let res = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        res = server.query_upstreams_hedged(
                            &targets,
                            client,
                            &bytes,
                            &query,
                            attempt_deadline,
                        ) => res,
                    };
                    if let Ok((raw_data, response)) = res {
                        let (_raw, response, cnames, addresses, fresh_ttl) = server
                            .finalize_upstream_response(
                                key.ipv6_disabled,
                                &query,
                                raw_data,
                                response,
                            )
                            .await;
                        if let Some(fresh_ttl) = fresh_ttl {
                            let now = Instant::now();
                            let stale_until =
                                now + fresh_ttl + Duration::from_secs(STALE_GRACE_SECS);
                            let cached = CachedResponse {
                                response,
                                cnames: cnames.clone(),
                                addresses: addresses.clone(),
                                inserted_at: now,
                                fresh_ttl,
                                stale_until,
                                last_accessed_at: now,
                                refresh_cooldown_until: None,
                            };
                            server
                                .response_cache
                                .lock()
                                .unwrap()
                                .put(key.clone(), cached.clone());
                            server
                                .learn_records(client, &domain, &cnames, &addresses, now)
                                .await;
                            refreshed = Some(cached);
                            break;
                        }
                    }
                }
                if let Some(cached) = refreshed {
                    guard.complete(InflightState::Cached(cached));
                } else {
                    let cooldown_until =
                        Instant::now() + Duration::from_secs(STALE_REFRESH_COOLDOWN_SECS);
                    let mut cache = server.response_cache.lock().unwrap();
                    if let Some(existing) = cache.peek_mut(&key) {
                        existing.refresh_cooldown_until = Some(cooldown_until);
                    }
                    guard.complete(InflightState::Failed);
                }
            });
            self.track_bg_handle(handle);
        }
    }
    async fn wait_singleflight(
        &self,
        mut rx: watch::Receiver<InflightState>,
        wait_deadline: tokio::time::Instant,
    ) -> io::Result<InflightState> {
        match timeout_at(
            wait_deadline,
            rx.wait_for(|v| !matches!(v, InflightState::Pending)),
        )
        .await
        {
            Ok(Ok(state)) => {
                let s = state.clone();
                if matches!(s, InflightState::Failed | InflightState::Pending) {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "all DNS upstreams failed",
                    ))
                } else {
                    Ok(s)
                }
            }
            _ => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "DNS upstream timed out",
            )),
        }
    }
    async fn forward(
        self: Arc<Self>,
        client: SocketAddr,
        bytes: &[u8],
        query: &Message,
        deadline: tokio::time::Instant,
    ) -> io::Result<Vec<u8>> {
        let domain = canonical(&query.query().unwrap().name().to_ascii());
        let mut decision = self.router.route_dns(&self.cfg.router, &domain).await?;
        if decision.matched_rule.is_none() {
            for parent in self
                .table
                .get_cname_parents(&self.cfg.router, client.ip(), &domain)
            {
                if let Ok(parent_decision) =
                    self.router.route_dns(&self.cfg.router, &parent).await
                {
                    if parent_decision.matched_rule.is_some() {
                        decision = parent_decision;
                        break;
                    }
                }
            }
        }
        let matched_cfg = self
            .config
            .connector
            .iter()
            .find(|c| c.name == decision.outbound)
            .ok_or_else(|| io::Error::other("DNS connector not found"))?;
        if matched_cfg.proto == "block" {
            return Ok(message::error_reply(query, ResponseCode::Refused));
        }
        let ipv6_disabled = self.cfg.disable_aaaa || !matched_cfg.exit_ipv6_enabled();
        if ipv6_disabled
            && query
                .query()
                .is_some_and(|q| q.query_type() == RecordType::AAAA)
        {
            return Ok(message::error_reply(query, ResponseCode::NoError));
        }
        let chosen = if decision.matched_rule.is_some() {
            if let Some(custom_dns) = matched_cfg
                .dns
                .as_ref()
                .filter(|v| !v.is_empty() && *v != &self.cfg.default_servers)
            {
                custom_dns
            } else if matched_cfg.proto == "tcp" {
                matched_cfg
                    .dns
                    .as_ref()
                    .filter(|v| !v.is_empty())
                    .unwrap_or(&self.cfg.default_servers)
            } else {
                &self.cfg.default_servers
            }
        } else {
            &self.cfg.default_servers
        };
        let (targets, saw_block) = self.resolve_upstream_targets(chosen).await?;
        if targets.is_empty() {
            if saw_block {
                return Ok(message::error_reply(query, ResponseCode::Refused));
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no DNS upstream configured",
            ));
        }
        let route_scope = Self::route_scope_key(&targets);
        log::debug!(
            "DNS client={client} domain={domain} rule={:?} domain_outbound={} targets={route_scope}",
            decision.matched_rule,
            decision.outbound,
        );

        let now = Instant::now();
        let mut stale_entry: Option<CachedResponse> = None;
        if let Some(key) = Self::cache_key(query, &domain, &route_scope, ipv6_disabled) {
            let lookup = {
                let mut cache = self.response_cache.lock().unwrap();
                if let Some(entry) = cache.get_mut(&key) {
                    entry.last_accessed_at = now;
                    Some(entry.clone())
                } else {
                    None
                }
            };
            if let Some(entry) = lookup {
                let elapsed = now.saturating_duration_since(entry.inserted_at);
                if elapsed < entry.fresh_ttl {
                    if !self.cfg.stale_while_revalidate
                        && elapsed.saturating_mul(4) >= entry.fresh_ttl.saturating_mul(3)
                    {
                        self.maybe_spawn_prefetch(
                            key.clone(),
                            targets.clone(),
                            client,
                            bytes.to_vec(),
                            query.clone(),
                        );
                    }
                    if let Some(wire) = Self::build_cached_reply(&entry, query, now, false) {
                        self.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
                        self.learn_records(
                            client,
                            &domain,
                            &entry.cnames,
                            &entry.addresses,
                            now,
                        )
                        .await;
                        return Ok(wire);
                    }
                } else if self.cfg.stale_while_revalidate {
                    if let Some(wire) = Self::build_cached_reply(&entry, query, now, true) {
                        if entry
                            .refresh_cooldown_until
                            .is_none_or(|until| now >= until)
                        {
                            self.spawn_swr_refresh(
                                key,
                                domain.clone(),
                                targets,
                                client,
                                bytes.to_vec(),
                                query.clone(),
                            );
                        }
                        self.counters.stale_hits.fetch_add(1, Ordering::Relaxed);
                        self.learn_records(
                            client,
                            &domain,
                            &entry.cnames,
                            &entry.addresses,
                            now,
                        )
                        .await;
                        return Ok(wire);
                    }
                } else if now <= entry.stale_until {
                    stale_entry = Some(entry);
                }
            }

            let rx = self.spawn_singleflight_leader(
                key,
                targets.clone(),
                client,
                bytes.to_vec(),
                query.clone(),
            );
            let wait_deadline = if stale_entry.is_some() {
                (tokio::time::Instant::now() + Duration::from_millis(STALE_REFRESH_GRACE_MS))
                    .min(deadline)
            } else {
                deadline
            };
            match self.wait_singleflight(rx, wait_deadline).await {
                Ok(InflightState::Cached(entry)) => {
                    let learn_now = Instant::now();
                    self.learn_records(
                        client,
                        &domain,
                        &entry.cnames,
                        &entry.addresses,
                        learn_now,
                    )
                    .await;
                    if let Some(wire) = Self::build_cached_reply(&entry, query, learn_now, false) {
                        return Ok(wire);
                    }
                }
                Ok(InflightState::Raw(raw_data)) => {
                    if let Ok(resp) = Message::from_vec(&raw_data) {
                        let cnames = message::cname_chain(query, &resp);
                        let addresses = message::addresses(query, &resp);
                        self.learn_records(client, &domain, &cnames, &addresses, Instant::now())
                            .await;
                    }
                    return Ok(Self::patch_raw_reply(raw_data, query));
                }
                Ok(InflightState::Pending | InflightState::Failed) | Err(_) => {
                    if let Some(entry) = stale_entry {
                        if let Some(wire) = Self::build_cached_reply(&entry, query, now, true) {
                            self.counters.stale_hits.fetch_add(1, Ordering::Relaxed);
                            self.learn_records(
                                client,
                                &domain,
                                &entry.cnames,
                                &entry.addresses,
                                now,
                            )
                            .await;
                            return Ok(wire);
                        }
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "all DNS upstreams failed",
                    ));
                }
            }
        }

        // Fallback path for queries carrying non-cacheable EDNS options (e.g. NSID / ECS)
        let (raw_data, response) = self
            .query_upstreams_hedged(&targets, client, bytes, query, deadline)
            .await?;
        let (raw_data, _response, cnames, addresses, _) = self
            .finalize_upstream_response(ipv6_disabled, query, raw_data, response)
            .await;
        self.learn_records(client, &domain, &cnames, &addresses, Instant::now())
            .await;
        Ok(raw_data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{DefaultRouter, resolver::Resolver};
    use hickory_proto::{
        op::Query,
        rr::{Name, RData, Record, RecordType, rdata::A},
    };
    async fn mock(ip: &str, code: ResponseCode) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let ip = ip.parse().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = vec![0; 65535];
            loop {
                let (n, c) = socket.recv_from(&mut buf).await.unwrap();
                let q = Message::from_vec(&buf[..n]).unwrap();
                let mut r = Message::new();
                r.set_id(q.id())
                    .set_message_type(MessageType::Response)
                    .set_response_code(code)
                    .add_query(q.queries()[0].clone());
                if code == ResponseCode::NoError {
                    r.add_answer(Record::from_rdata(
                        q.queries()[0].name().clone(),
                        60,
                        RData::A(A(ip)),
                    ));
                }
                socket.send_to(&r.to_vec().unwrap(), c).await.unwrap();
            }
        });
        (addr, task)
    }
    async fn send(socket: &UdpSocket, dns: SocketAddr, name: &str, id: u16) -> Message {
        let mut q = Message::new();
        q.set_id(id)
            .add_query(Query::query(Name::from_ascii(name).unwrap(), RecordType::A));
        socket.send_to(&q.to_vec().unwrap(), dns).await.unwrap();
        let mut buf = vec![0; 65535];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        Message::from_vec(&buf[..n]).unwrap()
    }
    fn configuration(first: SocketAddr, second: SocketAddr) -> Config {
        toml::from_str(&format!(
            r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["{first}","{second}"]
upstream_timeout_ms=40
request_timeout_ms=400
[[connector]]
name="default"
proto="tcp"
dns=["{second}"]
[[connector]]
name="other"
proto="tcp"
dns=["{second}"]
[[connector]]
name="deny"
proto="block"
[[data]]
name="names"
format="domain-suffix"
data="other.example"
[[data]]
name="blocked"
format="domain-suffix"
data="blocked.example"
[[router]]
name="main"
default="default"
[[router.route_rules]]
name="names"
select="other"
exclude=[]
[[router.route_rules]]
name="blocked"
select="deny"
exclude=[]
"#
        ))
        .unwrap()
    }
    #[tokio::test]
    async fn per_request_routing_learning_and_shutdown() {
        let (first, a) = mock("1.1.1.1", ResponseCode::NoError).await;
        let (second, b) = mock("8.8.8.8", ResponseCode::NoError).await;
        let cfg = configuration(first, second);
        cfg.validate().unwrap();
        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let mut router =
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await;
        router.dns_table = Some(table.clone());
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();
        let router = Arc::new(router);
        let server = DnsServer::bind(settings, cfg, router.clone(), table.clone())
            .await
            .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let one = send(&client, addr, "default.example", 7).await;
        let two = send(&client, addr, "other.example", 7).await;
        assert_eq!(
            one.answers()[0].data(),
            &RData::A(A("1.1.1.1".parse().unwrap()))
        );
        assert_eq!(
            two.answers()[0].data(),
            &RData::A(A("8.8.8.8".parse().unwrap()))
        );
        assert_eq!(
            table.get_domains(
                "main",
                client.local_addr().unwrap().ip(),
                "8.8.8.8".parse().unwrap()
            ),
            vec!["other.example"]
        );
        assert_eq!(
            send(&client, addr, "blocked.example", 8)
                .await
                .response_code(),
            ResponseCode::Refused
        );
        let mut aaaa = Message::new();
        aaaa.set_id(9).add_query(Query::query(
            Name::from_ascii("default.example").unwrap(),
            RecordType::AAAA,
        ));
        let mut cfg_no_aaaa = configuration(first, second);
        cfg_no_aaaa.dns.as_mut().unwrap().disable_aaaa = true;
        cfg_no_aaaa.dns.as_mut().unwrap().endpoint = "127.0.0.1:0".into();
        let srv_no_aaaa = DnsServer::bind(
            cfg_no_aaaa.dns.clone().unwrap(),
            cfg_no_aaaa,
            router.clone(),
            table.clone(),
        )
        .await
        .unwrap();
        let addr_no_aaaa = srv_no_aaaa.socket.local_addr().unwrap();
        let tok_no_aaaa = CancellationToken::new();
        let task_no_aaaa = tokio::spawn(srv_no_aaaa.run(tok_no_aaaa.clone()));
        client
            .send_to(&aaaa.to_vec().unwrap(), addr_no_aaaa)
            .await
            .unwrap();
        let mut buf = vec![0; 512];
        let (n, _) = client.recv_from(&mut buf).await.unwrap();
        let resp_aaaa = Message::from_vec(&buf[..n]).unwrap();
        assert_eq!(resp_aaaa.response_code(), ResponseCode::NoError);
        assert!(resp_aaaa.answers().is_empty());
        tok_no_aaaa.cancel();
        let _ = task_no_aaaa.await;
        let route = router
            .route_with_context(
                "tproxy",
                "main",
                &crate::util::RunAddr {
                    addr: "8.8.8.8".into(),
                    port: 443,
                    udp: false,
                },
                &crate::def::RouteContext {
                    client_ip: Some(client.local_addr().unwrap().ip()),
                    client_port: Some(client.local_addr().unwrap().port()),
                    use_dns_mapping: true,
                    sniffed_domain: None,
                },
            )
            .await;
        assert_eq!(route, "other");
        let client2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (left, right) = tokio::join!(
            send(&client, addr, "other.example", 10),
            send(&client2, addr, "default.example", 10)
        );
        assert_eq!(
            left.answers()[0].data(),
            &RData::A(A("8.8.8.8".parse().unwrap()))
        );
        assert_eq!(
            right.answers()[0].data(),
            &RData::A(A("1.1.1.1".parse().unwrap()))
        );
        token.cancel();
        task.await.unwrap().unwrap();
        assert!(UdpSocket::bind(addr).await.is_ok());
        a.abort();
        b.abort();
    }
    #[tokio::test]
    async fn failover_nxdomain_and_servfail() {
        let (first, a) = mock("1.1.1.1", ResponseCode::ServFail).await;
        let (second, b) = mock("8.8.8.8", ResponseCode::NXDomain).await;
        let cfg = configuration(first, second);
        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let table = Arc::new(IpDomainTable::new(10, 10, 100));
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();
        let server = DnsServer::bind(settings, cfg, router, table).await.unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(
            send(&client, addr, "default.example", 1)
                .await
                .response_code(),
            ResponseCode::NXDomain
        );
        a.abort();
        b.abort();
        assert_eq!(
            send(&client, addr, "default.example", 2)
                .await
                .response_code(),
            ResponseCode::ServFail
        );
        token.cancel();
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn runtime_bind_failure_and_cancel() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = configuration("1.1.1.1:53".parse().unwrap(), "8.8.8.8:53".parse().unwrap());
        cfg.dns.as_mut().unwrap().endpoint = occupied.local_addr().unwrap().to_string();
        let token = CancellationToken::new();
        let error = crate::run(crate::RunOptions {
            config: cfg.clone(),
            observe_registry: proxy_observe::ObserveRegistry::new(),
            shutdown: token.clone(),
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        drop(occupied);
        token.cancel();
        tokio::time::timeout(
            Duration::from_secs(2),
            crate::run(crate::RunOptions {
                config: cfg,
                observe_registry: proxy_observe::ObserveRegistry::new(),
                shutdown: token,
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }
    #[tokio::test]
    async fn overload_is_bounded_and_cancel_releases_socket() {
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = configuration(
            upstream.local_addr().unwrap(),
            upstream.local_addr().unwrap(),
        );
        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();
        settings.max_concurrent_requests = 1;
        settings.upstream_timeout_ms = 5000;
        let server = DnsServer::bind(
            settings,
            cfg,
            router,
            Arc::new(IpDomainTable::new(10, 10, 60)),
        )
        .await
        .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(token.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut query = Message::new();
        query.add_query(Query::query(
            Name::from_ascii("default.example").unwrap(),
            RecordType::A,
        ));
        let bytes = query.to_vec().unwrap();
        client.send_to(&bytes, addr).await.unwrap();
        let mut buf = [0; 1024];
        tokio::time::timeout(Duration::from_secs(1), upstream.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        client.send_to(&bytes, addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while server.counters.overloaded.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        token.cancel();
        task.await.unwrap().unwrap();
        drop(server);
        assert!(UdpSocket::bind(addr).await.is_ok());
    }

    async fn mock_custom(
        ip: Arc<StdMutex<&'static str>>,
        ttl: u32,
        delay_ms: Arc<AtomicU64>,
        hits: Arc<AtomicU64>,
        blackhole: Arc<std::sync::atomic::AtomicBool>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = vec![0; 65535];
            loop {
                let (n, c) = socket.recv_from(&mut buf).await.unwrap();
                hits.fetch_add(1, Ordering::Relaxed);
                if blackhole.load(Ordering::Relaxed) {
                    continue;
                }
                let d = delay_ms.load(Ordering::Relaxed);
                if d > 0 {
                    tokio::time::sleep(Duration::from_millis(d)).await;
                }
                let q = Message::from_vec(&buf[..n]).unwrap();
                let cur_ip: std::net::Ipv4Addr = ip.lock().unwrap().parse().unwrap();
                let mut r = Message::new();
                r.set_id(q.id())
                    .set_message_type(MessageType::Response)
                    .set_response_code(ResponseCode::NoError)
                    .add_query(q.queries()[0].clone())
                    .add_answer(Record::from_rdata(
                        q.queries()[0].name().clone(),
                        ttl,
                        RData::A(A(cur_ip)),
                    ));
                socket.send_to(&r.to_vec().unwrap(), c).await.unwrap();
            }
        });
        (addr, task)
    }

    #[tokio::test]
    async fn hedged_upstream_avoids_slow_first_server() {
        let hits1 = Arc::new(AtomicU64::new(0));
        let hits2 = Arc::new(AtomicU64::new(0));
        let (s1, t1) = mock_custom(
            Arc::new(StdMutex::new("1.1.1.1")),
            60,
            Arc::new(AtomicU64::new(0)),
            hits1.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .await;
        let (s2, t2) = mock_custom(
            Arc::new(StdMutex::new("2.2.2.2")),
            60,
            Arc::new(AtomicU64::new(5)),
            hits2.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await;
        let mut cfg = configuration(s1, s2);
        let settings = cfg.dns.as_mut().unwrap();
        settings.upstream_timeout_ms = 2000;
        settings.request_timeout_ms = 4000;
        settings.endpoint = "127.0.0.1:0".into();

        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let server = DnsServer::bind(
            settings.clone(),
            cfg,
            router,
            Arc::new(IpDomainTable::new(100, 10, 100)),
        )
        .await
        .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let start = Instant::now();
        let resp = send(&client, addr, "hedged.example", 42).await;
        let elapsed = start.elapsed();

        assert_eq!(
            resp.answers()[0].data(),
            &RData::A(A("2.2.2.2".parse().unwrap()))
        );
        assert!(
            elapsed < Duration::from_millis(600),
            "hedged query should avoid full 2000ms timeout, took {elapsed:?}"
        );
        assert_eq!(hits1.load(Ordering::Relaxed), 1);
        assert_eq!(hits2.load(Ordering::Relaxed), 1);

        token.cancel();
        task.await.unwrap().unwrap();
        t1.abort();
        t2.abort();
    }

    #[tokio::test]
    async fn response_cache_isolation_and_singleflight_coalescing() {
        let hits = Arc::new(AtomicU64::new(0));
        let (s1, t1) = mock_custom(
            Arc::new(StdMutex::new("9.9.9.9")),
            60,
            Arc::new(AtomicU64::new(60)),
            hits.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await;
        let mut cfg = configuration(s1, s1);
        let settings = cfg.dns.as_mut().unwrap();
        settings.upstream_timeout_ms = 2000;
        settings.request_timeout_ms = 4000;
        settings.endpoint = "127.0.0.1:0".into();

        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let server = DnsServer::bind(settings.clone(), cfg, router, table.clone())
            .await
            .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(token.clone()));

        let c1 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let c2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let c3 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (r1, r2, r3) = tokio::join!(
            send(&c1, addr, "sf.example", 101),
            send(&c2, addr, "sf.example", 102),
            send(&c3, addr, "sf.example", 103)
        );
        assert_eq!(r1.id(), 101);
        assert_eq!(r2.id(), 102);
        assert_eq!(r3.id(), 103);
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Wait a beat and query again from a 4th client socket -> cache hit (still 1 upstream hit!)
        let c4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let r4 = send(&c4, addr, "sf.example", 104).await;
        assert_eq!(r4.id(), 104);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(
            table.get_domains("main", "127.0.0.1".parse().unwrap(), "9.9.9.9".parse().unwrap()),
            vec!["sf.example"]
        );

        token.cancel();
        task.await.unwrap().unwrap();
        t1.abort();
    }

    #[tokio::test]
    async fn stale_grace_fallback_and_background_refresh() {
        let ip_ref = Arc::new(StdMutex::new("10.10.10.1"));
        let delay_ms = Arc::new(AtomicU64::new(0));
        let hits = Arc::new(AtomicU64::new(0));
        let (s1, t1) = mock_custom(
            ip_ref.clone(),
            1,
            delay_ms.clone(),
            hits.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await;
        let mut cfg = configuration(s1, s1);
        let settings = cfg.dns.as_mut().unwrap();
        settings.upstream_timeout_ms = 2000;
        settings.request_timeout_ms = 4000;
        settings.endpoint = "127.0.0.1:0".into();

        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let server = DnsServer::bind(
            settings.clone(),
            cfg,
            router,
            Arc::new(IpDomainTable::new(100, 10, 100)),
        )
        .await
        .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(token.clone()));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let first = send(&client, addr, "stale.example", 201).await;
        assert_eq!(
            first.answers()[0].data(),
            &RData::A(A("10.10.10.1".parse().unwrap()))
        );

        // Let the 1s TTL expire, then make upstream take 450ms (> 250ms stale grace) with new IP
        tokio::time::sleep(Duration::from_millis(1100)).await;
        *ip_ref.lock().unwrap() = "10.10.10.2";
        delay_ms.store(450, Ordering::Relaxed);

        let start = Instant::now();
        let second = send(&client, addr, "stale.example", 202).await;
        let elapsed = start.elapsed();
        assert_eq!(
            second.answers()[0].data(),
            &RData::A(A("10.10.10.1".parse().unwrap()))
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "stale grace should return within ~250ms, took {elapsed:?}"
        );
        assert_eq!(server.counters.stale_hits.load(Ordering::Relaxed), 1);

        // Wait for the background singleflight leader to finish refreshing cache with 10.10.10.2
        tokio::time::sleep(Duration::from_millis(350)).await;
        let third = send(&client, addr, "stale.example", 203).await;
        assert_eq!(
            third.answers()[0].data(),
            &RData::A(A("10.10.10.2".parse().unwrap()))
        );

        token.cancel();
        task.await.unwrap().unwrap();
        t1.abort();
    }

    #[tokio::test]
    async fn routes_dns_upstream_by_server_ip_via_ordinary_router() {
        // Demonstrates:
        // 1) domain matches rule pointing to a proxy connector (without custom dns) -> picks default_servers
        // 2) chosen DNS server IP routes through ordinary router CIDR rules (NOT forced to domain's outbound!)
        // 3) chosen DNS server IP routed to "block" returns Refused; "Direct" sends normally
        let (s_direct, t_direct) = mock("10.20.30.40", ResponseCode::NoError).await;
        let (s_default_srv, t_default_srv) = mock("50.60.70.80", ResponseCode::NoError).await;
        let cfg: Config = toml::from_str(&format!(
            r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["{s_default_srv}"]

[[connector]]
name="direct"
proto="tcp"
dns=["{s_direct}"]

[[connector]]
name="proxy_us"
proto="tcp"

[[connector]]
name="deny"
proto="block"

[[data]]
name="us_domains"
format="domain-suffix"
data="us.example"

[[data]]
name="cn_domains"
format="domain-suffix"
data="cn.example"

[[data]]
name="blocked_dns_ip"
format="cidr"
data="127.0.0.1/32"

[[router]]
name="main"
default="direct"
[[router.route_rules]]
name="us_domains"
select="proxy_us"
exclude=[]
[[router.route_rules]]
name="cn_domains"
select="direct"
exclude=[]
"#
        ))
        .unwrap();
        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let mut router =
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await;
        router.dns_table = Some(table.clone());
        let router = Arc::new(router);

        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();
        let server = DnsServer::bind(settings, cfg.clone(), router.clone(), table.clone())
            .await
            .unwrap();

        // Check resolve_upstream_targets routes 127.0.0.1 -> direct (not proxy_us), and if blocked -> Refused
        let (targets, saw_block) = server
            .resolve_upstream_targets(&[s_default_srv.to_string()])
            .await
            .unwrap();
        assert!(!saw_block);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].outbound, "direct");

        // Now verify full query flow for domain matched to proxy_us (uses default_servers routed via direct)
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(token.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let r_us = send(&client, addr, "us.example", 401).await;
        assert_eq!(
            r_us.answers()[0].data(),
            &RData::A(A("50.60.70.80".parse().unwrap()))
        );
        let r_cn = send(&client, addr, "cn.example", 402).await;
        assert_eq!(
            r_cn.answers()[0].data(),
            &RData::A(A("10.20.30.40".parse().unwrap()))
        );
        token.cancel();
        task.await.unwrap().unwrap();

        // Also verify blocking the DNS server IP itself yields Refused
        let mut cfg_block_srv = cfg;
        cfg_block_srv.router[0].route_rules.as_mut().unwrap().insert(
            0,
            crate::def::config::RouteRule {
                name: "blocked_dns_ip".into(),
                select: "deny".into(),
                exclude: vec![],
                domain_to_ip: None,
                dns: None,
            },
        );
        let router2 = Arc::new(
            DefaultRouter::new(
                &cfg_block_srv.router,
                cfg_block_srv.data.as_ref().unwrap(),
                Resolver::new(),
            )
            .await,
        );
        let mut settings2 = cfg_block_srv.dns.clone().unwrap();
        settings2.endpoint = "127.0.0.1:0".into();
        let server2 = DnsServer::bind(settings2, cfg_block_srv, router2, table)
            .await
            .unwrap();
        let addr2 = server2.socket.local_addr().unwrap();
        let tok2 = CancellationToken::new();
        let task2 = tokio::spawn(server2.run(tok2.clone()));
        let r_blocked = send(&client, addr2, "us.example", 403).await;
        assert_eq!(r_blocked.response_code(), ResponseCode::Refused);
        tok2.cancel();
        task2.await.unwrap().unwrap();

        t_direct.abort();
        t_default_srv.abort();
    }

    #[tokio::test]
    async fn stale_while_revalidate_serves_immediately_and_retries_async() {
        let ip_ref = Arc::new(StdMutex::new("10.10.20.1"));
        let fail_count = Arc::new(AtomicU64::new(0));
        let hits = Arc::new(AtomicU64::new(0));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let upstream = socket.local_addr().unwrap();
        let ip_c = ip_ref.clone();
        let fail_c = fail_count.clone();
        let hits_c = hits.clone();
        let t_up = tokio::spawn(async move {
            let mut buf = vec![0; 65535];
            loop {
                let (n, c) = socket.recv_from(&mut buf).await.unwrap();
                let q = Message::from_vec(&buf[..n]).unwrap();
                hits_c.fetch_add(1, Ordering::Relaxed);
                let mut r = Message::new();
                r.set_id(q.id())
                    .set_message_type(MessageType::Response)
                    .add_query(q.queries()[0].clone());
                let rem = fail_c.load(Ordering::Relaxed);
                if rem > 0 {
                    fail_c.fetch_sub(1, Ordering::Relaxed);
                    r.set_response_code(ResponseCode::ServFail);
                } else {
                    let ip: std::net::Ipv4Addr = ip_c.lock().unwrap().parse().unwrap();
                    r.set_response_code(ResponseCode::NoError);
                    r.add_answer(Record::from_rdata(
                        q.queries()[0].name().clone(),
                        1,
                        RData::A(A(ip)),
                    ));
                }
                socket.send_to(&r.to_vec().unwrap(), c).await.unwrap();
            }
        });

        let mut cfg = configuration(upstream, upstream);
        let settings = cfg.dns.as_mut().unwrap();
        settings.stale_while_revalidate = true;
        settings.cache_idle_evict_secs = 2;
        settings.cache_refresh_retries = 2;
        settings.upstream_timeout_ms = 200;
        settings.request_timeout_ms = 1000;
        settings.endpoint = "127.0.0.1:0".into();

        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let server = DnsServer::bind(
            settings.clone(),
            cfg,
            router,
            Arc::new(IpDomainTable::new(100, 10, 100)),
        )
        .await
        .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(token.clone()));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let first = send(&client, addr, "swr.example", 501).await;
        assert_eq!(
            first.answers()[0].data(),
            &RData::A(A("10.10.20.1".parse().unwrap()))
        );

        // Expire the 1s TTL, fail the first refresh attempt, succeed on retry #1 with 10.10.20.2.
        // Send 3 concurrent requests before the retry finishes and verify only ONE background refresh task runs!
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let hits_before = hits.load(Ordering::Relaxed);
        *ip_ref.lock().unwrap() = "10.10.20.2";
        fail_count.store(1, Ordering::Relaxed);

        let start = Instant::now();
        let (s1, s2, s3) = tokio::join!(
            send(&client, addr, "swr.example", 502),
            send(&client, addr, "swr.example", 503),
            send(&client, addr, "swr.example", 504),
        );
        let elapsed = start.elapsed();
        for resp in [&s1, &s2, &s3] {
            assert_eq!(
                resp.answers()[0].data(),
                &RData::A(A("10.10.20.1".parse().unwrap()))
            );
        }
        assert!(
            elapsed < Duration::from_millis(100),
            "SWR must serve stale cache immediately without waiting for upstream, took {elapsed:?}"
        );
        assert_eq!(server.counters.stale_hits.load(Ordering::Relaxed), 3);

        // Wait for async retry (backoff 500ms) to finish updating cache
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert_eq!(
            hits.load(Ordering::Relaxed) - hits_before,
            2,
            "3 concurrent expired queries must trigger only 1 background refresh (1 fail + 1 retry)"
        );
        let third = send(&client, addr, "swr.example", 505).await;
        assert_eq!(
            third.answers()[0].data(),
            &RData::A(A("10.10.20.2".parse().unwrap()))
        );

        // Even if we prune now, entry was accessed recently -> NOT evicted!
        server.prune_response_cache();
        assert_eq!(server.response_cache.lock().unwrap().len(), 1);

        // After idle > cache_idle_evict_secs (2s), prune_response_cache evicts it to free memory
        tokio::time::sleep(Duration::from_millis(2200)).await;
        server.prune_response_cache();
        assert_eq!(server.response_cache.lock().unwrap().len(), 0);

        token.cancel();
        task.await.unwrap().unwrap();
        t_up.abort();
    }

    #[tokio::test]
    async fn per_connector_ipv6_false_blocks_aaaa_strips_https_ipv6hint_and_handles_cname() {
        use hickory_proto::rr::rdata::{
            AAAA, CNAME, HTTPS,
            svcb::{Alpn, IpHint, SVCB, SvcParamKey, SvcParamValue},
        };
        use std::sync::atomic::AtomicUsize;

        let upstream_aaaa_hits = Arc::new(AtomicUsize::new(0));
        let upstream_aaaa_hits_srv = upstream_aaaa_hits.clone();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let upstream = socket.local_addr().unwrap();
        let t_up = tokio::spawn(async move {
            let mut buf = vec![0; 65535];
            loop {
                let (n, c) = socket.recv_from(&mut buf).await.unwrap();
                let q = Message::from_vec(&buf[..n]).unwrap();
                let q0 = q.queries()[0].clone();
                let qname = canonical(&q0.name().to_ascii());
                let mut r = Message::new();
                r.set_id(q.id())
                    .set_message_type(MessageType::Response)
                    .set_response_code(ResponseCode::NoError)
                    .add_query(q0.clone());
                match q0.query_type() {
                    RecordType::A => {
                        r.add_answer(Record::from_rdata(
                            q0.name().clone(),
                            60,
                            RData::A(A("203.0.113.10".parse().unwrap())),
                        ));
                    }
                    RecordType::AAAA => {
                        upstream_aaaa_hits_srv.fetch_add(1, Ordering::Relaxed);
                        if qname == "alias.dual.example" {
                            r.add_answer(Record::from_rdata(
                                q0.name().clone(),
                                60,
                                RData::CNAME(CNAME(Name::from_ascii("cdn.v4only.example.").unwrap())),
                            ));
                            r.add_answer(Record::from_rdata(
                                Name::from_ascii("cdn.v4only.example.").unwrap(),
                                60,
                                RData::AAAA(AAAA("2001:db8::99".parse().unwrap())),
                            ));
                        } else {
                            r.add_answer(Record::from_rdata(
                                q0.name().clone(),
                                60,
                                RData::AAAA(AAAA("2001:db8::1".parse().unwrap())),
                            ));
                        }
                    }
                    RecordType::HTTPS => {
                        let svcb = SVCB::new(
                            1,
                            Name::root(),
                            vec![
                                (
                                    SvcParamKey::Alpn,
                                    SvcParamValue::Alpn(Alpn(vec![
                                        "h3".to_string(),
                                        "h2".to_string(),
                                    ])),
                                ),
                                (
                                    SvcParamKey::Ipv4Hint,
                                    SvcParamValue::Ipv4Hint(IpHint(vec![A("203.0.113.10"
                                        .parse()
                                        .unwrap())])),
                                ),
                                (
                                    SvcParamKey::Ipv6Hint,
                                    SvcParamValue::Ipv6Hint(IpHint(vec![AAAA("2001:db8::10"
                                        .parse()
                                        .unwrap())])),
                                ),
                            ],
                        );
                        r.add_answer(Record::from_rdata(
                            q0.name().clone(),
                            60,
                            RData::HTTPS(HTTPS(svcb)),
                        ));
                    }
                    _ => {}
                }
                socket.send_to(&r.to_vec().unwrap(), c).await.unwrap();
            }
        });

        let cfg: Config = toml::from_str(&format!(
            r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["{upstream}"]
disable_aaaa=false
upstream_timeout_ms=200
request_timeout_ms=1000
[[connector]]
name="dual"
proto="tcp"
[[connector]]
name="v4only"
proto="h3"
endpoint="https://relay.example.com:443"
pw="secret"
ipv6=false
tunnel_ipv6=true
[[connector]]
name="tunnel_v4_only"
proto="h3"
endpoint="https://relay.example.com:443"
pw="secret"
tunnel_ipv6=false
[[data]]
name="v4domains"
format="domain-suffix"
data="v4only.example"
[[data]]
name="tunnel_v4_domains"
format="domain-suffix"
data="tunnelv4.example"
[[router]]
name="main"
default="dual"
[[router.route_rules]]
name="v4domains"
select="v4only"
exclude=[]
[[router.route_rules]]
name="tunnel_v4_domains"
select="tunnel_v4_only"
exclude=[]
"#
        ))
        .unwrap();
        cfg.validate().unwrap();
        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let router = Arc::new(
            DefaultRouter::new(&cfg.router, cfg.data.as_ref().unwrap(), Resolver::new()).await,
        );
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();
        let server = DnsServer::bind(settings, cfg, router, table.clone())
            .await
            .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let query_type = |name: &str, rtype: RecordType, id: u16| {
            let client = &client;
            let name = name.to_string();
            async move {
                let mut q = Message::new();
                q.set_id(id)
                    .add_query(Query::query(Name::from_ascii(&name).unwrap(), rtype));
                client.send_to(&q.to_vec().unwrap(), addr).await.unwrap();
                let mut buf = vec![0; 65535];
                let (n, _) =
                    tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
                        .await
                        .unwrap()
                        .unwrap();
                Message::from_vec(&buf[..n]).unwrap()
            }
        };

        // 1. Direct v4only domain: A works, AAAA returns empty NOERROR without hitting upstream
        let v4_a = query_type("app.v4only.example.", RecordType::A, 601).await;
        assert_eq!(v4_a.answers().len(), 1);
        let v4_aaaa = query_type("app.v4only.example.", RecordType::AAAA, 602).await;
        assert_eq!(v4_aaaa.response_code(), ResponseCode::NoError);
        assert!(v4_aaaa.answers().is_empty());
        assert_eq!(upstream_aaaa_hits.load(Ordering::Relaxed), 0);

        // 2. Dual domain still returns AAAA normally
        let dual_aaaa = query_type("ok.dual.example.", RecordType::AAAA, 603).await;
        assert_eq!(dual_aaaa.answers().len(), 1);
        assert_eq!(upstream_aaaa_hits.load(Ordering::Relaxed), 1);

        // 3. HTTPS query on v4only strips ipv6hint while preserving alpn and ipv4hint
        let v4_https = query_type("app.v4only.example.", RecordType::HTTPS, 604).await;
        assert_eq!(v4_https.answers().len(), 1);
        let RData::HTTPS(https) = v4_https.answers()[0].data() else {
            panic!("expected HTTPS record");
        };
        assert!(
            https
                .0
                .svc_params()
                .iter()
                .any(|(k, _)| *k == SvcParamKey::Alpn)
        );
        assert!(
            https
                .0
                .svc_params()
                .iter()
                .any(|(k, _)| *k == SvcParamKey::Ipv4Hint)
        );
        assert!(
            !https
                .0
                .svc_params()
                .iter()
                .any(|(k, _)| *k == SvcParamKey::Ipv6Hint)
        );
        assert!(
            table
                .get_domains(
                    "main",
                    client.local_addr().unwrap().ip(),
                    "2001:db8::10".parse().unwrap()
                )
                .is_empty()
        );

        // 4. Dual domain that CNAMEs to v4only target strips AAAA on first uncached query
        let cname_aaaa = query_type("alias.dual.example.", RecordType::AAAA, 605).await;
        assert_eq!(cname_aaaa.response_code(), ResponseCode::NoError);
        assert!(cname_aaaa.answers().is_empty());
        assert!(
            table
                .get_domains(
                    "main",
                    client.local_addr().unwrap().ip(),
                    "2001:db8::99".parse().unwrap()
                )
                .is_empty()
        );

        // 5. tunnel_ipv6=false alone does NOT block exit AAAA or strip HTTPS ipv6hint
        let tunnel_v4_aaaa = query_type("ok.tunnelv4.example.", RecordType::AAAA, 606).await;
        assert_eq!(tunnel_v4_aaaa.answers().len(), 1);
        assert_eq!(upstream_aaaa_hits.load(Ordering::Relaxed), 3);
        let tunnel_v4_https = query_type("ok.tunnelv4.example.", RecordType::HTTPS, 607).await;
        let RData::HTTPS(tunnel_https) = tunnel_v4_https.answers()[0].data() else {
            panic!("expected HTTPS record");
        };
        assert!(
            tunnel_https
                .0
                .svc_params()
                .iter()
                .any(|(k, _)| *k == SvcParamKey::Ipv6Hint)
        );

        token.cancel();
        task.await.unwrap().unwrap();
        t_up.abort();
    }

    #[tokio::test]
    async fn upstream_timeout_notifies_reader_and_shares_connector_cache() {
        use crate::def::{RunStream, RunUdpReader, RunUdpWriter};
        use std::sync::atomic::AtomicUsize;

        struct StallingReader {
            timeouts: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl RunUdpReader for StallingReader {
            async fn read(&mut self) -> io::Result<UDPPacket> {
                std::future::pending::<()>().await;
                unreachable!()
            }
            fn note_timeout(&mut self) {
                self.timeouts.fetch_add(1, Ordering::Relaxed);
            }
        }
        struct NoopWriter;
        #[async_trait::async_trait]
        impl RunUdpWriter for NoopWriter {
            async fn write(&self, _packet: UDPPacket) -> io::Result<()> {
                Ok(())
            }
        }
        struct MockConnector {
            timeouts: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl RunConnector for MockConnector {
            async fn connect(&self, _addr: String) -> io::Result<Box<dyn RunStream>> {
                Err(io::Error::other("unused"))
            }
            async fn udp_tunnel(
                &self,
                _src_addr: String,
            ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
                Ok(Some((
                    Box::new(StallingReader {
                        timeouts: self.timeouts.clone(),
                    }),
                    Box::new(NoopWriter),
                )))
            }
        }

        let cfg: Config = toml::from_str(
            r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["1.1.1.1:53"]
disable_aaaa=false
upstream_timeout_ms=550
request_timeout_ms=1500
[[connector]]
name="shared"
proto="tcp"
[[router]]
name="main"
default="shared"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let router = Arc::new(DefaultRouter::new(&cfg.router, &[], Resolver::new()).await);
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();

        let timeouts = Arc::new(AtomicUsize::new(0));
        let shared_cache: ConnectorCache = Arc::new(Mutex::new(HashMap::new()));
        shared_cache.lock().await.insert(
            "shared".to_string(),
            Arc::new(Box::new(MockConnector {
                timeouts: timeouts.clone(),
            })),
        );

        let server =
            DnsServer::bind_with_cache(settings, cfg, router, table, shared_cache.clone())
                .await
                .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut q = Message::new();
        q.set_id(707).add_query(Query::query(
            Name::from_ascii("timeout.example.").unwrap(),
            RecordType::A,
        ));
        client.send_to(&q.to_vec().unwrap(), addr).await.unwrap();
        let mut buf = vec![0; 65535];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let resp = Message::from_vec(&buf[..n]).unwrap();
        assert_eq!(resp.response_code(), ResponseCode::ServFail);
        assert_eq!(timeouts.load(Ordering::Relaxed), 1);

        token.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dns_server_keeps_udp_writer_alive_over_h3_and_h2_tunnels() {
        use crate::def::{RunAccStream, RunListener};
        use crate::listener::h3::H3Listener;
        use crate::object::config::ObjectConfig;

        let (upstream, t_up) = mock("203.0.113.55", ResponseCode::NoError).await;
        let probe_tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe_tcp.local_addr().unwrap().port();
        drop(probe_tcp);
        let listen_addr = format!("127.0.0.1:{port}");

        let listener_cfg = crate::def::config::Listener {
            name: "test-h3".to_string(),
            proto: "h3".to_string(),
            endpoint: listen_addr.clone(),
            router: "default".to_string(),
            user: None,
            pw: Some("secret123".to_string()),
            options: None,
        };
        let obj_cfg = ObjectConfig {
            server_id: "test".to_string(),
            listener: listener_cfg,
            connector: HashMap::new(),
        };
        let h3_listener = H3Listener::new(obj_cfg);
        let acceptor = Arc::new(h3_listener.listen(&listen_addr).await.unwrap());
        let acc_clone = acceptor.clone();
        let acc_task = tokio::spawn(async move {
            while let Ok((acc_stream, _)) = acc_clone.accept().await {
                tokio::spawn(async move {
                    if let RunAccStream::UDPSocket((mut r, w)) = acc_stream {
                        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                        let mut buf = vec![0u8; 65535];
                        while let Ok(pkt) = r.read().await {
                            let dst: SocketAddr =
                                format!("{}:{}", pkt.meta.dst_addr, pkt.meta.dst_port)
                                    .parse()
                                    .unwrap();
                            sock.send_to(&pkt.data, dst).await.unwrap();
                            // Wait for UDP reply while keeping `r` alive — if the client dropped
                            // its writer early, `r.read()` would return EOF and abort here!
                            tokio::select! {
                                res = sock.recv_from(&mut buf) => {
                                    if let Ok((n, _)) = res {
                                        let _ = w.write(UDPPacket {
                                            meta: pkt.meta,
                                            data: buf[..n].to_vec(),
                                        }).await;
                                    }
                                }
                                eof = r.read() => {
                                    if eof.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });

        for endpoint in [
            format!("h3c://127.0.0.1:{port}"),
            format!("h2c://127.0.0.1:{port}"),
        ] {
            let cfg: Config = toml::from_str(&format!(
                r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["{upstream}"]
disable_aaaa=false
upstream_timeout_ms=1500
request_timeout_ms=3000
[[connector]]
name="tunnel"
proto="h3"
endpoint="{endpoint}"
pw="secret123"
[[router]]
name="main"
default="tunnel"
"#
            ))
            .unwrap();
            cfg.validate().unwrap();
            let table = Arc::new(IpDomainTable::new(100, 10, 100));
            let router = Arc::new(DefaultRouter::new(&cfg.router, &[], Resolver::new()).await);
            let mut settings = cfg.dns.clone().unwrap();
            settings.endpoint = "127.0.0.1:0".into();

            let server = DnsServer::bind(settings, cfg, router, table).await.unwrap();
            let addr = server.socket.local_addr().unwrap();
            let token = CancellationToken::new();
            let task = tokio::spawn(server.run(token.clone()));

            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut q = Message::new();
            q.set_id(808).add_query(Query::query(
                Name::from_ascii("tunnel.example.").unwrap(),
                RecordType::A,
            ));
            client.send_to(&q.to_vec().unwrap(), addr).await.unwrap();
            let mut buf = vec![0; 65535];
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let resp = Message::from_vec(&buf[..n]).unwrap();
            assert_eq!(
                resp.response_code(),
                ResponseCode::NoError,
                "DNS over {endpoint} failed"
            );
            assert_eq!(resp.answers().len(), 1);

            token.cancel();
            task.await.unwrap().unwrap();
        }

        acc_task.abort();
        t_up.abort();
    }

    #[tokio::test]
    async fn writer_timeout_notifies_reader() {
        use crate::def::{RunStream, RunUdpReader, RunUdpWriter};
        use std::sync::atomic::AtomicUsize;

        struct IdleReader {
            timeouts: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl RunUdpReader for IdleReader {
            async fn read(&mut self) -> io::Result<UDPPacket> {
                std::future::pending::<()>().await;
                unreachable!()
            }
            fn note_timeout(&mut self) {
                self.timeouts.fetch_add(1, Ordering::Relaxed);
            }
        }
        struct StallingWriter;
        #[async_trait::async_trait]
        impl RunUdpWriter for StallingWriter {
            async fn write(&self, _packet: UDPPacket) -> io::Result<()> {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
        struct MockConnector {
            timeouts: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl RunConnector for MockConnector {
            async fn connect(&self, _addr: String) -> io::Result<Box<dyn RunStream>> {
                Err(io::Error::other("unused"))
            }
            async fn udp_tunnel(
                &self,
                _src_addr: String,
            ) -> io::Result<Option<(Box<dyn RunUdpReader>, Box<dyn RunUdpWriter>)>> {
                Ok(Some((
                    Box::new(IdleReader {
                        timeouts: self.timeouts.clone(),
                    }),
                    Box::new(StallingWriter),
                )))
            }
        }

        let cfg: Config = toml::from_str(
            r#"
listener=[]
[dns]
endpoint="127.0.0.1:5353"
router="main"
default_servers=["1.1.1.1:53"]
disable_aaaa=false
upstream_timeout_ms=550
request_timeout_ms=1500
[[connector]]
name="shared"
proto="tcp"
[[router]]
name="main"
default="shared"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let table = Arc::new(IpDomainTable::new(100, 10, 100));
        let router = Arc::new(DefaultRouter::new(&cfg.router, &[], Resolver::new()).await);
        let mut settings = cfg.dns.clone().unwrap();
        settings.endpoint = "127.0.0.1:0".into();

        let timeouts = Arc::new(AtomicUsize::new(0));
        let shared_cache: ConnectorCache = Arc::new(Mutex::new(HashMap::new()));
        shared_cache.lock().await.insert(
            "shared".to_string(),
            Arc::new(Box::new(MockConnector {
                timeouts: timeouts.clone(),
            })),
        );

        let server =
            DnsServer::bind_with_cache(settings, cfg, router, table, shared_cache)
                .await
                .unwrap();
        let addr = server.socket.local_addr().unwrap();
        let token = CancellationToken::new();
        let task = tokio::spawn(server.run(token.clone()));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut q = Message::new();
        q.set_id(708).add_query(Query::query(
            Name::from_ascii("write-timeout.example.").unwrap(),
            RecordType::A,
        ));
        client.send_to(&q.to_vec().unwrap(), addr).await.unwrap();
        let mut buf = vec![0; 65535];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let resp = Message::from_vec(&buf[..n]).unwrap();
        assert_eq!(resp.response_code(), ResponseCode::ServFail);
        assert_eq!(timeouts.load(Ordering::Relaxed), 1);

        token.cancel();
        task.await.unwrap().unwrap();
    }
}
