//! Connection helpers for the `bore` client.
//!
//! A client can reach the server directly or through an HTTP CONNECT proxy,
//! optionally wrapping the resulting connection in TLS. The control connection
//! is then upgraded with an HTTP/1.1 `Upgrade` request, so the server can sit
//! behind an ordinary HTTP reverse proxy instead of exposing its control port.

use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_util::either::Either;

use crate::proxy::Proxy;
use crate::shared::NETWORK_TIMEOUT;
use crate::upgrade;

/// A client transport that is either a plain TCP stream or a TLS stream on top
/// of one.
pub type Stream = Either<TcpStream, tokio_rustls::client::TlsStream<TcpStream>>;

/// Parameters for establishing a connection to the server.
#[derive(Clone)]
pub struct ConnectConfig {
    /// Destination host of the server.
    pub host: String,

    /// Destination port of the server.
    pub port: u16,

    /// Optional HTTP CONNECT proxy used to reach the server.
    pub proxy: Option<Proxy>,

    /// Whether to wrap the connection in TLS.
    pub tls: bool,

    /// Optional SNI / certificate hostname override. Defaults to `host`.
    pub tls_host: Option<String>,

    /// Path of the server's control endpoint.
    pub path: String,
}

impl ConnectConfig {
    /// Create a new connection config.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        proxy: Option<Proxy>,
        tls: bool,
        tls_host: Option<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            proxy,
            tls,
            tls_host,
            path: upgrade::DEFAULT_PATH.to_string(),
        }
    }

    /// The server name used for the TLS handshake and certificate validation.
    fn server_name(&self) -> &str {
        self.tls_host.as_deref().unwrap_or(&self.host)
    }

    /// The value of the `Host` header sent with the upgrade request.
    fn host_header(&self) -> String {
        let name = self.server_name();
        let name = if name.contains(':') && !name.starts_with('[') {
            format!("[{name}]")
        } else {
            name.to_string()
        };
        if self.port == 443 {
            name
        } else {
            format!("{name}:{}", self.port)
        }
    }
}

/// Connect to the server and upgrade the connection to the control protocol.
pub async fn connect(config: &ConnectConfig) -> Result<Stream> {
    let tcp = connect_tcp(&config.host, config.port, config.proxy.as_ref()).await?;
    let mut stream = if config.tls {
        let connector = tls_connector()?;
        let server_name = ServerName::try_from(config.server_name().to_string())
            .context("invalid TLS server name")?;
        let stream = timeout(NETWORK_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .context("TLS handshake timed out")?
            .context("TLS handshake failed")?;
        Either::Right(stream)
    } else {
        Either::Left(tcp)
    };

    timeout(
        NETWORK_TIMEOUT,
        upgrade::client(&mut stream, &config.host_header(), &config.path),
    )
    .await
    .context("control connection upgrade timed out")?
    .context("control connection upgrade failed")?;
    Ok(stream)
}

/// Open a TCP connection to the destination, through the proxy if one is set.
///
/// Connections to the local service being forwarded are always direct, so they
/// call [`connect_tcp`] with `None`.
pub async fn connect_tcp(host: &str, port: u16, proxy: Option<&Proxy>) -> Result<TcpStream> {
    match proxy {
        Some(proxy) => proxy.connect(host, port).await,
        None => match timeout(NETWORK_TIMEOUT, TcpStream::connect((host, port))).await {
            Ok(res) => res,
            Err(err) => Err(err.into()),
        }
        .with_context(|| format!("could not connect to {host}:{port}")),
    }
}

fn tls_connector() -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Parse a `--to` value into a connection config.
///
/// Accepts either `host` or `host:port`. The default port is 443 with TLS
/// (where a reverse proxy terminates it) and `default_port` otherwise. IPv6
/// addresses must be wrapped in brackets, e.g. `[::1]:7835`.
pub fn parse_connect_config(
    to: &str,
    default_port: u16,
    proxy: Option<Proxy>,
    tls: bool,
    tls_host: Option<String>,
) -> ConnectConfig {
    let default_port = if tls { 443 } else { default_port };
    let (host, port) = split_host_port(to, default_port);
    let tls_host = tls_host
        .or_else(|| (tls && host.parse::<std::net::IpAddr>().is_ok()).then(|| host.clone()));
    ConnectConfig::new(host, port, proxy, tls, tls_host)
}

/// Split `host:port` into its parts, defaulting the port to `default_port`.
fn split_host_port(to: &str, default_port: u16) -> (String, u16) {
    // Bracketed IPv6 address, optionally with a port.
    if let Some(rest) = to.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return (format!("[{host}]"), port);
        }
    }

    // Unbracketed host with a single colon is `host:port`; multiple colons
    // mean a bare IPv6 address, which has no port.
    if to.matches(':').count() == 1 {
        if let Some((host, port)) = to.rsplit_once(':') {
            if let Ok(port) = port.parse() {
                return (host.to_string(), port);
            }
        }
    }

    (to.to_string(), default_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_host_without_port() {
        assert_eq!(
            split_host_port("example.com", 7835),
            ("example.com".to_string(), 7835)
        );
    }

    #[test]
    fn splits_host_with_port() {
        assert_eq!(
            split_host_port("example.com:443", 7835),
            ("example.com".to_string(), 443)
        );
    }

    #[test]
    fn splits_bracketed_ipv6_with_port() {
        assert_eq!(
            split_host_port("[::1]:443", 7835),
            ("[::1]".to_string(), 443)
        );
    }

    #[test]
    fn keeps_bracketed_ipv6_without_port() {
        assert_eq!(split_host_port("[::1]", 7835), ("[::1]".to_string(), 7835));
    }

    #[test]
    fn treats_bare_ipv6_as_host() {
        assert_eq!(split_host_port("::1", 7835), ("::1".to_string(), 7835));
    }

    #[test]
    fn tls_host_defaults_to_ip() {
        let cfg = parse_connect_config("127.0.0.1:443", 7835, None, true, None);
        assert_eq!(cfg.tls_host.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn tls_host_left_unset_for_dns_names() {
        let cfg = parse_connect_config("relay.example.com:443", 7835, None, true, None);
        assert_eq!(cfg.tls_host, None);
    }

    #[test]
    fn tls_defaults_to_port_443() {
        let cfg = parse_connect_config("relay.example.com", 7835, None, true, None);
        assert_eq!(cfg.port, 443);
    }

    #[test]
    fn plain_tcp_defaults_to_the_control_port() {
        let cfg = parse_connect_config("relay.example.com", 7835, None, false, None);
        assert_eq!(cfg.port, 7835);
    }

    #[test]
    fn explicit_port_wins_over_the_tls_default() {
        let cfg = parse_connect_config("relay.example.com:8443", 7835, None, true, None);
        assert_eq!(cfg.port, 8443);
    }

    #[test]
    fn host_header_omits_the_default_tls_port() {
        let cfg = parse_connect_config("relay.example.com:443", 7835, None, true, None);
        assert_eq!(cfg.host_header(), "relay.example.com");
    }

    #[test]
    fn host_header_keeps_non_default_ports() {
        let cfg = parse_connect_config("relay.example.com:8443", 7835, None, true, None);
        assert_eq!(cfg.host_header(), "relay.example.com:8443");
    }
}
