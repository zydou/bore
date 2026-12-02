//! Server implementation for the `bore` service.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::{info, info_span, warn, Instrument};
use uuid::Uuid;

use crate::auth::Authenticator;
use crate::shared::{
    ClientMessage, Delimited, ServerMessage, CONTROL_PORT, NETWORK_TIMEOUT, TUNNEL_PORT,
};
use crate::upgrade;

/// Response for requests that do not match a live tunnel.
const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Maximum byte length of a tunnel name (a DNS label).
const MAX_NAME_LENGTH: usize = 63;

/// State structure for the server.
pub struct Server {
    /// Public domain that tunnels are served under, e.g. `bore.example.com`.
    domain: String,

    /// Optional secret used to authenticate clients.
    auth: Option<Authenticator>,

    /// Concurrent map of IDs to incoming tunnel connections.
    conns: Arc<DashMap<Uuid, PendingConnection>>,

    /// Concurrent map of tunnel names to their control connection.
    tunnels: Arc<DashMap<String, mpsc::Sender<Uuid>>>,

    /// IP address where the server will bind to.
    bind_addr: IpAddr,
}

/// An incoming tunnel connection, waiting for its client to accept it.
struct PendingConnection {
    /// Connection from the reverse proxy.
    stream: TcpStream,

    /// Request head read while routing the connection, replayed to the client.
    head: Vec<u8>,
}

impl Server {
    /// Create a new server that serves tunnels under the given public domain.
    pub fn new(secret: Option<&str>, domain: &str) -> Self {
        let domain = domain.trim_matches('.').to_ascii_lowercase();
        assert!(!domain.is_empty(), "must provide a tunnel domain");
        Server {
            domain,
            auth: secret.map(Authenticator::new),
            conns: Arc::new(DashMap::new()),
            tunnels: Arc::new(DashMap::new()),
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }

    /// Set the IP address where the server will bind to.
    pub fn set_bind_addr(&mut self, bind_addr: IpAddr) {
        self.bind_addr = bind_addr;
    }

    /// Start the server, listening for control and tunnel connections.
    pub async fn listen(self) -> Result<()> {
        let control = TcpListener::bind((self.bind_addr, CONTROL_PORT)).await?;
        let tunnel = TcpListener::bind((self.bind_addr, TUNNEL_PORT)).await?;
        self.serve(control, tunnel).await
    }

    /// Serve on already-bound listeners.
    ///
    /// Tests use this with ephemeral ports so they never contend for the fixed
    /// production ports and can run concurrently.
    pub async fn serve(self, control: TcpListener, tunnel: TcpListener) -> Result<()> {
        let this = Arc::new(self);
        info!(
            control = ?control.local_addr()?,
            tunnel = ?tunnel.local_addr()?,
            "server listening"
        );

        tokio::try_join!(this.accept_control(control), this.accept_tunnels(tunnel),)?;
        Ok(())
    }

    async fn accept_control(self: &Arc<Self>, listener: TcpListener) -> Result<()> {
        loop {
            let (stream, addr) = listener.accept().await?;
            let this = Arc::clone(self);
            tokio::spawn(
                async move {
                    info!("incoming connection");
                    if let Err(err) = this.handle_connection(stream).await {
                        warn!(%err, "connection exited with error");
                    } else {
                        info!("connection exited");
                    }
                }
                .instrument(info_span!("control", ?addr)),
            );
        }
    }

    async fn accept_tunnels(self: &Arc<Self>, listener: TcpListener) -> Result<()> {
        loop {
            let (stream, addr) = listener.accept().await?;
            let this = Arc::clone(self);
            tokio::spawn(
                async move {
                    if let Err(err) = this.handle_tunnel(stream).await {
                        warn!(%err, "tunnel connection exited with error");
                    }
                }
                .instrument(info_span!("tunnel", ?addr)),
            );
        }
    }

    async fn handle_connection(&self, mut stream: TcpStream) -> Result<()> {
        // Every connection starts as an HTTP/1.1 upgrade request, so the
        // control port can sit behind an ordinary reverse proxy.
        match timeout(NETWORK_TIMEOUT, upgrade::server(&mut stream)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(%err, "connection upgrade failed");
                return Ok(());
            }
            Err(_) => {
                warn!("timed out waiting for the connection upgrade");
                return Ok(());
            }
        }

        let mut stream = Delimited::new(stream);
        if let Some(auth) = &self.auth {
            if let Err(err) = auth.server_handshake(&mut stream).await {
                warn!(%err, "server handshake failed");
                stream.send(ServerMessage::Error(err.to_string())).await?;
                return Ok(());
            }
        }

        match stream.recv_timeout().await? {
            Some(ClientMessage::Authenticate(_)) => {
                warn!("unexpected authenticate");
                Ok(())
            }
            Some(ClientMessage::Hello(name)) => {
                let (name, mut rx) = match self.allocate_name(name) {
                    Ok(allocated) => allocated,
                    Err(err) => {
                        stream.send(ServerMessage::Error(err)).await?;
                        return Ok(());
                    }
                };
                let url = format!("https://{name}.{}", self.domain);
                info!(%name, "new client");
                stream
                    .send(ServerMessage::Hello {
                        name: name.clone(),
                        url,
                    })
                    .await?;

                let result = serve_tunnel(&mut stream, &mut rx).await;
                self.tunnels.remove(&name);
                result
            }
            Some(ClientMessage::Accept(id)) => {
                info!(%id, "forwarding connection");
                match self.conns.remove(&id) {
                    Some((_, mut pending)) => {
                        let mut parts = stream.into_parts();
                        debug_assert!(parts.write_buf.is_empty(), "framed write buffer not empty");
                        // Replay the request head read while routing the tunnel
                        // connection, then splice the two connections together.
                        parts.io.write_all(&pending.head).await?;
                        pending.stream.write_all(&parts.read_buf).await?;
                        tokio::io::copy_bidirectional(&mut pending.stream, &mut parts.io).await?;
                    }
                    None => warn!(%id, "missing connection"),
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Route a connection from the reverse proxy to the client that owns the
    /// tunnel named by the request's `Host` header.
    async fn handle_tunnel(&self, mut stream: TcpStream) -> Result<()> {
        let head = match timeout(NETWORK_TIMEOUT, upgrade::read_headers(&mut stream)).await {
            Ok(Ok(head)) => head,
            Ok(Err(err)) => {
                warn!(%err, "could not read the tunnel request");
                return Ok(());
            }
            Err(_) => {
                warn!("timed out reading the tunnel request");
                return Ok(());
            }
        };

        let host = upgrade::header_value(&head, "host").unwrap_or_default();
        let Some(name) = self.tunnel_name(host) else {
            stream.write_all(NOT_FOUND).await?;
            return Ok(());
        };
        let Some(sender) = self.tunnels.get(&name).map(|entry| entry.value().clone()) else {
            warn!(%name, "no client for tunnel");
            stream.write_all(NOT_FOUND).await?;
            return Ok(());
        };

        let id = Uuid::new_v4();
        self.conns.insert(
            id,
            PendingConnection {
                stream,
                head: head.into_bytes(),
            },
        );
        let conns = Arc::clone(&self.conns);
        tokio::spawn(async move {
            // Remove stale entries to avoid memory leaks.
            sleep(Duration::from_secs(10)).await;
            if conns.remove(&id).is_some() {
                warn!(%id, "removed stale connection");
            }
        });

        if sender.send(id).await.is_err() {
            self.conns.remove(&id);
        }
        Ok(())
    }

    /// Extract the tunnel name from a `Host` header.
    fn tunnel_name(&self, host: &str) -> Option<String> {
        let host = host.split(':').next()?.to_ascii_lowercase();
        let name = host.strip_suffix(&format!(".{}", self.domain))?;
        valid_name(name).then(|| name.to_string())
    }

    /// Reserve a name for a new tunnel, generating a random one if requested.
    fn allocate_name(
        &self,
        requested: Option<String>,
    ) -> Result<(String, mpsc::Receiver<Uuid>), String> {
        let (tx, rx) = mpsc::channel(16);
        match requested {
            Some(name) => {
                let name = name.to_ascii_lowercase();
                if !valid_name(&name) {
                    return Err(format!(
                        "invalid tunnel name {name:?}: use letters, digits, and hyphens"
                    ));
                }
                match self.tunnels.entry(name.clone()) {
                    Entry::Occupied(_) => Err(format!("tunnel name {name:?} is already in use")),
                    Entry::Vacant(entry) => {
                        entry.insert(tx);
                        Ok((name, rx))
                    }
                }
            }
            None => loop {
                let name = random_name();
                if let Entry::Vacant(entry) = self.tunnels.entry(name.clone()) {
                    entry.insert(tx.clone());
                    return Ok((name, rx));
                }
            },
        }
    }
}

/// Send heartbeats and connection requests until the control connection ends.
async fn serve_tunnel(
    stream: &mut Delimited<TcpStream>,
    rx: &mut mpsc::Receiver<Uuid>,
) -> Result<()> {
    let mut heartbeat = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if stream.send(ServerMessage::Heartbeat).await.is_err() {
                    // Assume that the TCP connection has been dropped.
                    return Ok(());
                }
            }
            id = rx.recv() => match id {
                Some(id) => stream.send(ServerMessage::Connection(id)).await?,
                None => return Ok(()),
            },
        }
    }
}

/// Whether `name` is a valid DNS label.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LENGTH
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Generate a random tunnel name.
fn random_name() -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..8)
        .map(|_| CHARSET[fastrand::usize(..CHARSET.len())] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tunnel_names() {
        for valid in ["a", "magpie", "a-b", "abc123", "0", "x-y-9"] {
            assert!(valid_name(valid), "{valid:?} should be valid");
        }
        let longest = "x".repeat(MAX_NAME_LENGTH);
        assert!(valid_name(&longest));

        for invalid in [
            "",
            "-a",
            "a-",
            "a.b",
            "A",
            "a_b",
            "a b",
            "x".repeat(MAX_NAME_LENGTH + 1).as_str(),
        ] {
            assert!(!valid_name(invalid), "{invalid:?} should be invalid");
        }
    }

    #[test]
    fn generates_valid_random_names() {
        for _ in 0..100 {
            let name = random_name();
            assert!(valid_name(&name), "{name:?} should be valid");
        }
    }

    #[test]
    fn extracts_the_tunnel_name_from_the_host() {
        let server = Server::new(None, "bore.example.com");
        for host in [
            "magpie.bore.example.com",
            "magpie.bore.example.com:443",
            "MAGPIE.BORE.EXAMPLE.COM",
        ] {
            assert_eq!(
                server.tunnel_name(host),
                Some("magpie".to_string()),
                "{host}"
            );
        }
        for host in [
            "bore.example.com",
            "magpie.other.com",
            "a.b.bore.example.com",
        ] {
            assert_eq!(server.tunnel_name(host), None, "{host}");
        }
    }
}
