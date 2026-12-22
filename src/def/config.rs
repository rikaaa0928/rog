use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize, Debug, Clone)]
pub struct Config {
    pub dns: Option<crate::dns::config::DnsConfig>,
    pub reverse_server: Option<ReverseServer>,
    pub listener: Vec<Listener>,
    pub router: Vec<Router>,
    pub data: Option<Vec<RouteData>>,
    pub connector: Vec<Connector>,
    pub server_id: Option<String>,
}

impl Config {
    pub fn apply_defaults(&mut self) {
        let default_servers = self
            .dns
            .as_ref()
            .map(|d| d.default_servers.clone())
            .filter(|v| !v.is_empty());
        let bootstrap_servers = self
            .dns
            .as_ref()
            .map(|d| d.bootstrap_servers.clone())
            .filter(|v| !v.is_empty());
        for conn in &mut self.connector {
            let explicit_conn_dns = conn.dns.clone().filter(|v| !v.is_empty());
            if explicit_conn_dns.is_none()
                && let Some(ref defaults) = default_servers
            {
                conn.dns = Some(defaults.clone());
            }
            let has_bootstrap = conn
                .options
                .as_ref()
                .is_some_and(|o| o.contains_key("bootstrap_dns"));
            if !has_bootstrap
                && let Some(fallback_dns) = bootstrap_servers
                    .as_ref()
                    .or(explicit_conn_dns.as_ref())
                    .or(default_servers.as_ref())
            {
                let bootstrap_val = toml::Value::Array(
                    fallback_dns
                        .iter()
                        .cloned()
                        .map(toml::Value::String)
                        .collect(),
                );
                conn.options
                    .get_or_insert_with(HashMap::new)
                    .insert("bootstrap_dns".to_string(), bootstrap_val);
            }
        }
    }

    pub fn validate(&self) -> std::io::Result<()> {
        if let Some(dns) = &self.dns {
            dns.validate(self)?;
        }
        if self
            .listener
            .iter()
            .filter(|listener| listener.proto.eq_ignore_ascii_case("tproxy"))
            .count()
            > 1
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "only one tproxy inbound listener is allowed per configuration; use mode = \"tcp+udp\" for both protocols",
            ));
        }
        for name in self.explicit_ebpf_direct_connectors() {
            if !self.connector.iter().any(|c| c.name == name) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unknown ebpf_direct_connectors connector: {name}"),
                ));
            }
        }
        Ok(())
    }

    pub fn explicit_ebpf_direct_connectors(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(dns) = &self.dns {
            for name in &dns.ebpf_direct_connectors {
                let trimmed = name.trim();
                if !trimmed.is_empty() && !names.iter().any(|n| n == trimmed) {
                    names.push(trimmed.to_string());
                }
            }
        }
        for listener in self
            .listener
            .iter()
            .filter(|l| l.proto.eq_ignore_ascii_case("tproxy"))
        {
            let opts = crate::listener::tproxy::TproxyOptions::from_listener(listener);
            for name in opts.ebpf_direct_connectors {
                if !names.iter().any(|n| n == &name) {
                    names.push(name);
                }
            }
        }
        names
    }

    pub fn resolve_ebpf_direct_connectors(&self) -> std::collections::HashSet<String> {
        let explicit = self.explicit_ebpf_direct_connectors();
        if !explicit.is_empty() {
            return explicit.into_iter().collect();
        }
        self.connector
            .iter()
            .filter(|c| c.proto == "tcp")
            .map(|c| c.name.clone())
            .collect()
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct ReverseServer {
    pub endpoint: String,
    pub options: Option<HashMap<String, toml::Value>>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Connector {
    pub dns: Option<Vec<String>>,
    pub endpoint: Option<String>,
    pub name: String,
    pub user: Option<String>,
    pub pw: Option<String>,
    pub proto: String,
    #[serde(default, alias = "exit_ipv6")]
    pub ipv6: Option<bool>,
    #[serde(default, alias = "entry_ipv6", alias = "transport_ipv6")]
    pub tunnel_ipv6: Option<bool>,
    pub options: Option<HashMap<String, toml::Value>>,
}

impl Connector {
    /// Whether traffic routed through / exiting this connector supports IPv6.
    /// Controls DNS AAAA/ipv6hint filtering and target IPv6 eligibility. Defaults to `true`.
    pub fn ipv6_enabled(&self) -> bool {
        self.exit_ipv6_enabled()
    }

    /// Explicit alias for `ipv6_enabled()`.
    pub fn exit_ipv6_enabled(&self) -> bool {
        if let Some(v) = self.ipv6 {
            return v;
        }
        if let Some(v) = self
            .options
            .as_ref()
            .and_then(|o| o.get("ipv6").or_else(|| o.get("exit_ipv6")))
            .and_then(|v| v.as_bool())
        {
            return v;
        }
        true
    }

    /// Whether dialing the connector's own tunnel endpoint may use IPv6.
    /// Independent from `ipv6` / `exit_ipv6`; defaults to `true`.
    pub fn tunnel_ipv6_enabled(&self) -> bool {
        if let Some(v) = self.tunnel_ipv6 {
            return v;
        }
        if let Some(v) = self
            .options
            .as_ref()
            .and_then(|o| {
                o.get("tunnel_ipv6")
                    .or_else(|| o.get("entry_ipv6"))
                    .or_else(|| o.get("transport_ipv6"))
            })
            .and_then(|v| v.as_bool())
        {
            return v;
        }
        true
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct Router {
    pub name: String,
    pub default: String,
    pub route_rules: Option<Vec<RouteRule>>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Listener {
    pub endpoint: String,
    pub name: String,
    pub user: Option<String>,
    pub pw: Option<String>,
    pub proto: String,
    pub router: String,
    pub options: Option<HashMap<String, toml::Value>>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct RouteRule {
    pub name: String,
    pub select: String,
    pub exclude: Vec<String>,
    pub domain_to_ip: Option<bool>,
    pub dns: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct RouteData {
    pub name: String,
    pub url: Option<String>,
    pub format: String,
    pub data: Option<String>,
    pub interval: Option<u64>,
}

#[cfg(test)]
mod tests {
    use crate::load_config_str;

    #[test]
    fn test_resolve_ebpf_direct_connectors() {
        let cfg = load_config_str(
            r#"
[dns]
endpoint = "127.0.0.1:5353"
router = "main"
default_servers = ["1.1.1.1:53"]

[[listener]]
name = "tp"
endpoint = "[::]:12345"
proto = "tproxy"
router = "main"

[[connector]]
name = "DirectA"
proto = "tcp"

[[connector]]
name = "DirectB"
proto = "tcp"

[[router]]
name = "main"
default = "DirectA"
"#,
        )
        .unwrap();
        let resolved = cfg.resolve_ebpf_direct_connectors();
        assert_eq!(resolved.len(), 2);
        assert!(resolved.contains("DirectA"));
        assert!(resolved.contains("DirectB"));

        let cfg_explicit = load_config_str(
            r#"
[dns]
endpoint = "127.0.0.1:5353"
router = "main"
default_servers = ["1.1.1.1:53"]
ebpf_direct_connectors = ["DirectA"]

[[listener]]
name = "tp"
endpoint = "[::]:12345"
proto = "tproxy"
router = "main"

[[connector]]
name = "DirectA"
proto = "tcp"

[[connector]]
name = "DirectB"
proto = "tcp"

[[router]]
name = "main"
default = "DirectA"
"#,
        )
        .unwrap();
        let resolved_explicit = cfg_explicit.resolve_ebpf_direct_connectors();
        assert_eq!(resolved_explicit.len(), 1);
        assert!(resolved_explicit.contains("DirectA"));
        assert!(!resolved_explicit.contains("DirectB"));

        let err = load_config_str(
            r#"
[dns]
endpoint = "127.0.0.1:5353"
router = "main"
default_servers = ["1.1.1.1:53"]
ebpf_direct_connectors = ["NonExistent"]

[[listener]]
name = "tp"
endpoint = "[::]:12345"
proto = "tproxy"
router = "main"

[[connector]]
name = "DirectA"
proto = "tcp"

[[router]]
name = "main"
default = "DirectA"
"#,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown ebpf_direct_connectors connector: NonExistent")
        );
    }

    #[test]
    fn test_connector_ipv6_option_defaults_true_and_supports_override() {
        let cfg = load_config_str(
            r#"
[[listener]]
name = "socks"
endpoint = "127.0.0.1:1080"
proto = "socks5"
router = "main"

[[connector]]
name = "default_c"
proto = "tcp"

[[connector]]
name = "v4_top"
proto = "h3"
endpoint = "https://example.com:443"
ipv6 = false

[[connector]]
name = "v4_opt"
proto = "h3"
endpoint = "https://example.com:443"
[connector.options]
ipv6 = false

[[connector]]
name = "tunnel_v4_only"
proto = "h3"
endpoint = "https://example.com:443"
tunnel_ipv6 = false

[[connector]]
name = "alias_both"
proto = "h3"
endpoint = "https://example.com:443"
exit_ipv6 = false
entry_ipv6 = true

[[connector]]
name = "opts_split"
proto = "pb_tcp"
endpoint = "relay.example.com:9290"
[connector.options]
exit_ipv6 = true
transport_ipv6 = false

[[router]]
name = "main"
default = "default_c"
"#,
        )
        .unwrap();
        assert!(cfg.connector[0].ipv6_enabled());
        assert!(cfg.connector[0].tunnel_ipv6_enabled());

        // ipv6 = false disables exit/payload IPv6 ONLY; tunnel_ipv6 stays independent (true).
        assert!(!cfg.connector[1].ipv6_enabled());
        assert!(!cfg.connector[1].exit_ipv6_enabled());
        assert!(cfg.connector[1].tunnel_ipv6_enabled());

        assert!(!cfg.connector[2].ipv6_enabled());
        assert!(cfg.connector[2].tunnel_ipv6_enabled());

        // tunnel_ipv6 = false disables tunnel entry IPv6 ONLY; exit IPv6 stays true.
        assert!(cfg.connector[3].ipv6_enabled());
        assert!(!cfg.connector[3].tunnel_ipv6_enabled());

        assert!(!cfg.connector[4].ipv6_enabled());
        assert!(cfg.connector[4].tunnel_ipv6_enabled());

        assert!(cfg.connector[5].ipv6_enabled());
        assert!(!cfg.connector[5].tunnel_ipv6_enabled());
    }
}
