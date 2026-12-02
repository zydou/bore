//! Client implementation for the `bore` service.

use std::sync::Arc;

use anyhow::{bail, Result};
use tokio::io::AsyncWriteExt;
use tracing::{error, info, info_span, warn, Instrument};
use uuid::Uuid;

use crate::auth::Authenticator;
use crate::connect::{connect, ConnectConfig, Stream};
use crate::shared::{ClientMessage, Delimited, ServerMessage};

/// State structure for the client.
pub struct Client {
    /// Control connection to the server.
    conn: Option<Delimited<Stream>>,

    /// How to connect to the server (host, port, TLS).
    connect: ConnectConfig,

    // Local host that is forwarded.
    local_host: String,

    /// Local port that is forwarded.
    local_port: u16,

    /// Name assigned to the tunnel by the server.
    name: String,

    /// Public URL of the tunnel.
    url: String,

    /// Optional secret used to authenticate clients.
    auth: Option<Authenticator>,
}

impl Client {
    /// Create a new client.
    pub async fn new(
        local_host: &str,
        local_port: u16,
        connect: ConnectConfig,
        name: Option<&str>,
        secret: Option<&str>,
    ) -> Result<Self> {
        let mut stream = Delimited::new(connect_stream(&connect).await?);
        let auth = secret.map(Authenticator::new);
        if let Some(auth) = &auth {
            auth.client_handshake(&mut stream).await?;
        }

        stream
            .send(ClientMessage::Hello(name.map(str::to_string)))
            .await?;
        let (name, url) = match stream.recv_timeout().await? {
            Some(ServerMessage::Hello { name, url }) => (name, url),
            Some(ServerMessage::Error(message)) => bail!("server error: {message}"),
            Some(ServerMessage::Challenge(_)) => {
                bail!("server requires authentication, but no client secret was provided");
            }
            Some(_) => bail!("unexpected initial non-hello message"),
            None => bail!("unexpected EOF"),
        };
        info!(%name, "connected to server");
        info!("listening at {url}");

        Ok(Client {
            conn: Some(stream),
            connect,
            local_host: local_host.to_string(),
            local_port,
            name,
            url,
            auth,
        })
    }

    /// Returns the name assigned to the tunnel.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the public URL of the tunnel.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Start the client, listening for new connections.
    pub async fn listen(mut self) -> Result<()> {
        let mut conn = self.conn.take().unwrap();
        let this = Arc::new(self);
        loop {
            match conn.recv().await? {
                Some(ServerMessage::Hello { .. }) => warn!("unexpected hello"),
                Some(ServerMessage::Challenge(_)) => warn!("unexpected challenge"),
                Some(ServerMessage::Heartbeat) => (),
                Some(ServerMessage::Connection(id)) => {
                    let this = Arc::clone(&this);
                    tokio::spawn(
                        async move {
                            info!("new connection");
                            match this.handle_connection(id).await {
                                Ok(_) => info!("connection exited"),
                                Err(err) => warn!(%err, "connection exited with error"),
                            }
                        }
                        .instrument(info_span!("proxy", %id)),
                    );
                }
                Some(ServerMessage::Error(err)) => error!(%err, "server error"),
                None => return Ok(()),
            }
        }
    }

    async fn handle_connection(&self, id: Uuid) -> Result<()> {
        let mut remote_conn = Delimited::new(connect_stream(&self.connect).await?);
        if let Some(auth) = &self.auth {
            auth.client_handshake(&mut remote_conn).await?;
        }
        remote_conn.send(ClientMessage::Accept(id)).await?;
        // Connections to the local service are never routed through the proxy.
        let mut local_conn =
            crate::connect::connect_tcp(&self.local_host, self.local_port, None).await?;
        let mut parts = remote_conn.into_parts();
        debug_assert!(parts.write_buf.is_empty(), "framed write buffer not empty");
        local_conn.write_all(&parts.read_buf).await?; // mostly of the cases, this will be empty
        tokio::io::copy_bidirectional(&mut local_conn, &mut parts.io).await?;
        Ok(())
    }
}

/// Connect to the server using the configured transport.
async fn connect_stream(config: &ConnectConfig) -> Result<Stream> {
    connect(config).await
}
