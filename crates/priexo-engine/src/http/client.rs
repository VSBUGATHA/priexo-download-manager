//! reqwest client construction (one client per worker, shared rustls configuration).

use std::sync::Arc;
use std::time::Duration;

use reqwest::redirect::Policy;

use crate::error::EngineError;
use crate::network::{self, NetInterface, NetworkMonitor};
use crate::request::{HttpPreference, ProxyConfig};

/// Maximum redirects followed.
pub(crate) const MAX_REDIRECTS: usize = 10;

/// Builds the base rustls configuration: aws-lc-rs provider + the OS trust store
/// (rustls-platform-verifier). Cloning it shares the TLS session cache, so workers of the same
/// download resume TLS sessions instead of doing full handshakes.
pub(crate) fn base_tls_config() -> Result<rustls::ClientConfig, String> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_platform_verifier()
        .map_err(|e| e.to_string())
        .map(|b| b.with_no_client_auth())
}

/// Everything needed to build a client for a download.
#[derive(Clone)]
pub(crate) struct ClientSpec {
    pub proxy: ProxyConfig,
    pub http: HttpPreference,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub user_agent: String,
    pub tls: rustls::ClientConfig,
    /// Idle connections kept per host (1 for a segment worker's dedicated client).
    pub pool_max_idle: usize,
}

fn proxy_url(
    url: &str,
    username: &Option<String>,
    password: &Option<String>,
    socks: bool,
) -> Result<String, EngineError> {
    let invalid = |m: String| EngineError::InvalidUrl {
        message: format!("proxy: {m}"),
    };
    let with_scheme = if url.contains("://") {
        url.to_string()
    } else if socks {
        format!("socks5h://{url}")
    } else {
        format!("http://{url}")
    };
    let mut u = url::Url::parse(&with_scheme).map_err(|e| invalid(e.to_string()))?;
    // socks5:// would resolve DNS locally; socks5h:// lets the proxy resolve (no DNS leaks).
    if socks && u.scheme() == "socks5" {
        u = url::Url::parse(&with_scheme.replacen("socks5://", "socks5h://", 1))
            .map_err(|e| invalid(e.to_string()))?;
    }
    if let Some(user) = username {
        u.set_username(user)
            .map_err(|_| invalid("cannot set user name".into()))?;
        u.set_password(password.as_deref())
            .map_err(|_| invalid("cannot set password".into()))?;
    }
    Ok(u.to_string())
}

fn base_builder(spec: &ClientSpec) -> reqwest::ClientBuilder {
    let mut tls = spec.tls.clone();
    tls.alpn_protocols = match spec.http {
        HttpPreference::Http1Only => vec![b"http/1.1".to_vec()],
        _ => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    };
    let b = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(spec.connect_timeout)
        .read_timeout(spec.read_timeout)
        .pool_max_idle_per_host(spec.pool_max_idle.max(1))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(Policy::limited(MAX_REDIRECTS))
        .referer(false)
        .user_agent(spec.user_agent.clone());
    match spec.http {
        HttpPreference::Http1Only => b.http1_only(),
        HttpPreference::Auto => b,
        HttpPreference::Http3Experimental => {
            #[cfg(feature = "http3")]
            {
                b.http3_prior_knowledge()
            }
            #[cfg(not(feature = "http3"))]
            {
                b
            }
        }
    }
}

fn apply_proxy_config(
    b: reqwest::ClientBuilder,
    proxy: &ProxyConfig,
) -> Result<reqwest::ClientBuilder, EngineError> {
    match proxy {
        ProxyConfig::None => Ok(b.no_proxy()),
        ProxyConfig::System => Ok(b),
        ProxyConfig::Http {
            url,
            username,
            password,
        } => {
            let p = reqwest::Proxy::all(proxy_url(url, &None, &None, false)?).map_err(|e| {
                EngineError::InvalidUrl {
                    message: format!("proxy: {e}"),
                }
            })?;
            let p = match username {
                Some(u) => p.basic_auth(u, password.as_deref().unwrap_or("")),
                None => p,
            };
            Ok(b.proxy(p))
        }
        ProxyConfig::Socks5 {
            url,
            username,
            password,
        } => Ok(b.proxy(
            reqwest::Proxy::all(proxy_url(url, username, password, true)?).map_err(|e| {
                EngineError::InvalidUrl {
                    message: format!("proxy: {e}"),
                }
            })?,
        )),
    }
}

/// Builds a dedicated client. HTTP/1.1-only clients open exactly one connection per
/// concurrent request, which — with one client per worker — means one socket per worker,
/// reused across that worker's sequential range requests.
pub(crate) fn build_client(spec: &ClientSpec) -> Result<reqwest::Client, EngineError> {
    let b = apply_proxy_config(base_builder(spec), &spec.proxy)?;
    b.build()
        .map_err(|e| EngineError::network(format!("cannot create HTTP client: {e}")))
}

/// Builds an HTTP client bound to `iface` (via the engine's per-interface SOCKS5h bridge
/// for direct traffic, or local-address binding when an upstream proxy or HTTP/3 is active).
/// Returns `(client, interface_generation)`.
pub(crate) async fn build_client_for_interface(
    spec: &ClientSpec,
    network: &Arc<NetworkMonitor>,
    iface: Option<&NetInterface>,
) -> Result<(reqwest::Client, u64), EngineError> {
    let Some(iface) = iface else {
        return Ok((build_client(spec)?, 0));
    };

    let use_bridge = spec.http != HttpPreference::Http3Experimental
        && (matches!(spec.proxy, ProxyConfig::None)
            || (matches!(spec.proxy, ProxyConfig::System) && !network::system_proxy_configured()));

    if use_bridge {
        let (iface_gen, socks_url) = network
            .proxy_for_interface(iface)
            .await
            .map_err(|e| EngineError::network(format!("interface bridge error: {e}")))?;
        let p = reqwest::Proxy::all(&socks_url)
            .map_err(|e| EngineError::network(format!("invalid internal bridge URL: {e}")))?;
        let client = base_builder(spec)
            .proxy(p)
            .build()
            .map_err(|e| EngineError::network(format!("cannot create HTTP client: {e}")))?;
        return Ok((client, iface_gen));
    }

    let mut b = apply_proxy_config(base_builder(spec), &spec.proxy)?;
    let proxy_is_loopback = match &spec.proxy {
        ProxyConfig::Http { url, .. } | ProxyConfig::Socks5 { url, .. } => {
            url.contains("127.0.0.1") || url.contains("localhost") || url.contains("[::1]")
        }
        _ => false,
    };
    if !proxy_is_loopback
        && let Some(local_ip) = iface.preferred_ip()
    {
        b = b.local_address(local_ip);
    }
    let client = b
        .build()
        .map_err(|e| EngineError::network(format!("cannot create HTTP client: {e}")))?;
    Ok((client, network.interface_generation(&iface.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_urls() {
        assert_eq!(
            proxy_url("proxy:3128", &None, &None, false).unwrap(),
            "http://proxy:3128/"
        );
        assert_eq!(
            proxy_url("socks5://h:1080", &None, &None, true).unwrap(),
            "socks5h://h:1080"
        );
        assert_eq!(
            proxy_url("h:1080", &Some("u".into()), &Some("p w".into()), true).unwrap(),
            "socks5h://u:p%20w@h:1080"
        );
        assert!(proxy_url("http://[bad", &None, &None, false).is_err());
    }

    #[test]
    fn clients_build_for_all_preferences() {
        let tls = base_tls_config().unwrap();
        for http in [
            HttpPreference::Http1Only,
            HttpPreference::Auto,
            HttpPreference::Http3Experimental,
        ] {
            for proxy in [
                ProxyConfig::None,
                ProxyConfig::System,
                ProxyConfig::Http {
                    url: "http://127.0.0.1:3128".into(),
                    username: Some("u".into()),
                    password: None,
                },
                ProxyConfig::Socks5 {
                    url: "127.0.0.1:1080".into(),
                    username: None,
                    password: None,
                },
            ] {
                let spec = ClientSpec {
                    proxy,
                    http,
                    connect_timeout: Duration::from_secs(5),
                    read_timeout: Duration::from_secs(5),
                    user_agent: "t".into(),
                    tls: tls.clone(),
                    pool_max_idle: 1,
                };
                build_client(&spec).unwrap();
            }
        }
    }
}
