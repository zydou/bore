//! HTTP/1.1 protocol upgrade for the control connection.
//!
//! The control connection carries null-delimited JSON over a byte stream. To
//! reach the server through an HTTP reverse proxy, both ends first upgrade a
//! regular HTTP/1.1 request: the client sends `GET <path>` with
//! `Connection: Upgrade` and `Upgrade: bore`, and the server replies with
//! `101 Switching Protocols`. The byte stream then carries the control
//! protocol unchanged. Proxies forward the switch verbatim, so the server
//! needs neither a dedicated port nor a dedicated hostname.

use anyhow::{bail, ensure, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Default path of the server's upgrade endpoint.
pub const DEFAULT_PATH: &str = "/bore";

/// Protocol name carried in the `Upgrade` header.
pub const PROTOCOL: &str = "bore";

/// Maximum size of an HTTP header block, including tunnel requests.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Upgrade a client connection to the control protocol.
pub async fn client<S>(stream: &mut S, host: &str, path: &str) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: {PROTOCOL}\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let response = read_headers(stream).await?;
    let status = response.lines().next().unwrap_or_default();
    let code = status.split_whitespace().nth(1).unwrap_or_default();
    ensure!(
        status.starts_with("HTTP/1.") && code == "101",
        "server refused the upgrade: {status}"
    );
    ensure!(
        header_has(&response, "upgrade", PROTOCOL),
        "server accepted a different protocol"
    );
    Ok(())
}

/// Accept an upgraded connection on the server.
///
/// The request path is not checked, so the endpoint works both when a proxy
/// forwards the path verbatim and when it strips a prefix first. A request
/// that is not an upgrade is answered with a short error response, which keeps
/// probes and stray browser visits from looking like a broken backend.
pub async fn server<S>(stream: &mut S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = read_headers(stream).await?;
    let request_line = request.lines().next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let _path = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    let reason = if method != "GET" {
        Some("expected a GET request")
    } else if !version.starts_with("HTTP/1.") {
        Some("unsupported HTTP version")
    } else if !header_has(&request, "connection", "upgrade") {
        Some("missing Connection: Upgrade")
    } else if !header_has(&request, "upgrade", PROTOCOL) {
        Some("missing or unexpected Upgrade protocol")
    } else {
        None
    };
    if let Some(reason) = reason {
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\n\
             Connection: close\r\n\
             Content-Type: text/plain\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {reason}\n",
            reason.len() + 1
        );
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await?;
        bail!("{reason}");
    }

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Connection: Upgrade\r\n\
         Upgrade: {PROTOCOL}\r\n\
         \r\n"
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

/// Read an HTTP header block one byte at a time, so nothing past it is consumed.
pub(crate) async fn read_headers<S>(stream: &mut S) -> Result<String>
where
    S: AsyncRead + Unpin,
{
    let mut headers = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .await
            .context("reading handshake headers")?;
        if n == 0 {
            bail!("connection closed during the handshake");
        }
        headers.push(byte[0]);
        if headers.ends_with(b"\r\n\r\n") {
            break;
        }
        if headers.len() > MAX_HEADER_BYTES {
            bail!("handshake headers exceed {MAX_HEADER_BYTES} bytes");
        }
    }
    String::from_utf8(headers).context("handshake headers are not valid UTF-8")
}

/// Value of the first header with the given name, if present.
pub(crate) fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Whether a header block carries `name` with `token` among its comma-separated values.
fn header_has(headers: &str, name: &str, token: &str) -> bool {
    headers.lines().skip(1).any(|line| {
        let Some((key, value)) = line.split_once(':') else {
            return false;
        };
        key.trim().eq_ignore_ascii_case(name)
            && value
                .split(',')
                .any(|value| value.trim().eq_ignore_ascii_case(token))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn handshake_round_trip() {
        let (mut cli, mut srv) = duplex(1024);
        let server_task = tokio::spawn(async move {
            server(&mut srv).await.unwrap();
            let mut buf = [0u8; 3];
            srv.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"abc");
        });

        client(&mut cli, "relay.example.com:443", DEFAULT_PATH)
            .await
            .unwrap();
        cli.write_all(b"abc").await.unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn server_rejects_other_protocols() {
        let (mut cli, mut srv) = duplex(1024);
        let server_task = tokio::spawn(async move { server(&mut srv).await.is_err() });

        cli.write_all(
            b"GET /bore HTTP/1.1\r\n\
              Host: relay.example.com\r\n\
              Connection: Upgrade\r\n\
              Upgrade: websocket\r\n\
              \r\n",
        )
        .await
        .unwrap();

        assert!(server_task.await.unwrap());
        let mut response = Vec::new();
        cli.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400 Bad Request"));
    }
}
