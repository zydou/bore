//! Connection helpers for the `bore` client.
//!
//! The server address is a URL: `https://host[:port][/path]` connects through
//! TLS, `http://host[:port][/path]` connects in plaintext, and a bare
//! `host[:port]` means plaintext on the control port. In every case the client
//! upgrades the connection with an HTTP/1.1 `Upgrade` request, so the server
//! can sit behind an ordinary HTTP reverse proxy instead of exposing its
//! control port.

use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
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
    /// Destination host of the server, without IPv6 brackets.
    pub host: String,

    /// Destination port of the server.
    pub port: u16,

    /// Optional HTTP CONNECT proxy used to reach the server.
    pub proxy: Option<Proxy>,

    /// Whether to wrap the connection in TLS.
    pub tls: bool,

    /// Path of the server's control endpoint.
    pub path: String,
}

impl ConnectConfig {
    /// The server name used for the TLS handshake and certificate validation.
    fn server_name(&self) -> &str {
        &self.host
    }

    /// The value of the `Host` header sent with the upgrade request.
    fn host_header(&self) -> String {
        let name = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.tls { 443 } else { 80 };
        if self.port == default_port {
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

/// Parse a `--to` URL into a connection config.
///
/// Accepts `http://host[:port][/path]`, `https://host[:port][/path]`, or a
/// bare `host[:port]`, which means plaintext on `default_port`. The scheme
/// sets the default port (80 or 443) and whether TLS is used; the path
/// defaults to `/bore`. IPv6 addresses must be wrapped in brackets,
/// e.g. `https://[::1]:8443/bore`.
pub fn parse_connect_config(
    to: &str,
    default_port: u16,
    proxy: Option<Proxy>,
) -> Result<ConnectConfig> {
    let (scheme, rest) = match to.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, to),
    };
    let (tls, default_port) = match scheme {
        None => (false, default_port),
        Some("http") => (false, 80),
        Some("https") => (true, 443),
        Some(other) => bail!("unsupported URL scheme {other:?}, use http or https"),
    };

    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, upgrade::DEFAULT_PATH.to_string()),
    };
    ensure!(
        !authority.contains('@'),
        "userinfo is not supported in {to:?}"
    );

    let (host, port) = split_host_port(authority, default_port);
    ensure!(!host.is_empty(), "missing host in {to:?}");
    Ok(ConnectConfig {
        host,
        port,
        proxy,
        tls,
        path,
    })
}

/// Split `host:port` into its parts, defaulting the port to `default_port`.
///
/// IPv6 brackets are removed from the returned host.
fn split_host_port(to: &str, default_port: u16) -> (String, u16) {
    // Bracketed IPv6 address, optionally with a port.
    if let Some(rest) = to.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return (host.to_string(), port);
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
        assert_eq!(split_host_port("[::1]:443", 7835), ("::1".to_string(), 443));
    }

    #[test]
    fn keeps_bracketed_ipv6_without_port() {
        assert_eq!(split_host_port("[::1]", 7835), ("::1".to_string(), 7835));
    }

    #[test]
    fn treats_bare_ipv6_as_host() {
        assert_eq!(split_host_port("::1", 7835), ("::1".to_string(), 7835));
    }

    #[test]
    fn https_url_defaults_to_port_443_and_the_control_path() {
        let cfg = parse_connect_config("https://relay.example.com", 7835, None).unwrap();
        assert!(cfg.tls);
        assert_eq!(cfg.port, 443);
        assert_eq!(cfg.path, "/bore");
        assert_eq!(cfg.host, "relay.example.com");
    }

    #[test]
    fn http_url_defaults_to_port_80() {
        let cfg = parse_connect_config("http://relay.example.com", 7835, None).unwrap();
        assert!(!cfg.tls);
        assert_eq!(cfg.port, 80);
    }

    #[test]
    fn url_keeps_an_explicit_port_and_path() {
        let cfg = parse_connect_config("https://relay.example.com:8443/ctl", 7835, None).unwrap();
        assert_eq!(cfg.port, 8443);
        assert_eq!(cfg.path, "/ctl");
    }

    #[test]
    fn bare_address_defaults_to_plain_control_port() {
        let cfg = parse_connect_config("relay.example.com", 7835, None).unwrap();
        assert!(!cfg.tls);
        assert_eq!(cfg.port, 7835);
        assert_eq!(cfg.path, "/bore");
    }

    #[test]
    fn rejects_unknown_schemes() {
        assert!(parse_connect_config("ftp://relay.example.com", 7835, None).is_err());
    }

    #[test]
    fn rejects_userinfo() {
        assert!(parse_connect_config("https://user@relay.example.com", 7835, None).is_err());
    }

    #[test]
    fn host_header_omits_the_default_tls_port() {
        let cfg = parse_connect_config("https://relay.example.com", 7835, None).unwrap();
        assert_eq!(cfg.host_header(), "relay.example.com");
    }

    #[test]
    fn host_header_keeps_non_default_ports() {
        let cfg = parse_connect_config("https://relay.example.com:8443/bore", 7835, None).unwrap();
        assert_eq!(cfg.host_header(), "relay.example.com:8443");
    }

    #[test]
    fn host_header_brackets_ipv6() {
        let cfg = parse_connect_config("https://[::1]:8443/bore", 7835, None).unwrap();
        assert_eq!(cfg.host, "::1");
        assert_eq!(cfg.host_header(), "[::1]:8443");
    }
}
