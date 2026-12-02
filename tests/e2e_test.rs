use std::time::Duration;

use anyhow::{anyhow, Result};
use bore_cli::{
    client::Client,
    connect::ConnectConfig,
    server::Server,
    shared::{CONTROL_PORT, TUNNEL_PORT},
};
use lazy_static::lazy_static;
use rstest::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time;

/// Domain used by the in-process server for the tests.
const DOMAIN: &str = "bore.test";

lazy_static! {
    /// Guard to make sure that tests are run serially, not concurrently.
    static ref SERIAL_GUARD: Mutex<()> = Mutex::new(());
}

/// Spawn the server and wait until its control port accepts connections.
///
/// Tests share the fixed control port, so a fixed sleep is not reliable: on a
/// loaded machine the listener may not be bound yet when the client dials.
async fn spawn_server(secret: Option<&str>) {
    tokio::spawn(Server::new(secret, DOMAIN).listen());
    let deadline = time::Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(("localhost", CONTROL_PORT))
        .await
        .is_err()
    {
        assert!(
            time::Instant::now() < deadline,
            "server did not start listening on port {CONTROL_PORT}"
        );
        time::sleep(Duration::from_millis(10)).await;
    }
}

/// Spawns a client with a randomly assigned local port, returning the listener
/// and the name of the tunnel.
async fn spawn_client(secret: Option<&str>) -> Result<(TcpListener, String)> {
    let listener = TcpListener::bind("localhost:0").await?;
    let local_port = listener.local_addr()?.port();
    let connect = ConnectConfig::plaintext("localhost", CONTROL_PORT);
    let client = Client::new("localhost", local_port, connect, None, secret).await?;
    let name = client.name().to_string();
    tokio::spawn(client.listen());
    Ok((listener, name))
}

/// Connect to the tunnel listener like the reverse proxy does for a request to
/// `https://{name}.{DOMAIN}`.
async fn connect_tunnel(name: &str) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect(("localhost", TUNNEL_PORT)).await?;
    stream
        .write_all(format!("GET / HTTP/1.1\r\nHost: {name}.{DOMAIN}\r\n\r\n").as_bytes())
        .await?;
    Ok(stream)
}

/// Read and discard an HTTP request head.
async fn read_http_head(stream: &mut TcpStream) -> Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await?;
        head.push(byte[0]);
    }
    Ok(())
}

#[rstest]
#[tokio::test]
async fn basic_proxy(#[values(None, Some(""), Some("abc"))] secret: Option<&str>) -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    spawn_server(secret).await;
    let (listener, name) = spawn_client(secret).await?;

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        read_http_head(&mut stream).await?;
        let mut buf = [0u8; 11];
        stream.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"hello world");

        stream.write_all(b"I can send a message too!").await?;
        anyhow::Ok(())
    });

    let mut stream = connect_tunnel(&name).await?;
    stream.write_all(b"hello world").await?;

    let mut buf = [0u8; 25];
    stream.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"I can send a message too!");

    // Ensure that the client end of the stream is closed now.
    assert_eq!(stream.read(&mut buf).await?, 0);

    // Also ensure that additional connections do not produce any data.
    let mut stream = connect_tunnel(&name).await?;
    assert_eq!(stream.read(&mut buf).await?, 0);

    Ok(())
}

#[rstest]
#[case(None, Some("my secret"))]
#[case(Some("my secret"), None)]
#[tokio::test]
async fn mismatched_secret(
    #[case] server_secret: Option<&str>,
    #[case] client_secret: Option<&str>,
) {
    let _guard = SERIAL_GUARD.lock().await;

    spawn_server(server_secret).await;
    assert!(spawn_client(client_secret).await.is_err());
}

#[tokio::test]
async fn invalid_address() -> Result<()> {
    // We don't need the serial guard for this test because it doesn't create a server.
    for malformed in ["localhost:7835", "http://localhost:7835", "ftp://localhost"] {
        assert!(
            bore_cli::connect::parse_connect_config(malformed, None).is_err(),
            "expected {malformed:?} to be rejected"
        );
    }

    async fn check_address(to: &str, use_secret: bool) -> Result<()> {
        let connect = bore_cli::connect::parse_connect_config(to, None)?;
        match Client::new(
            "localhost",
            5000,
            connect,
            None,
            use_secret.then_some("a secret"),
        )
        .await
        {
            Ok(_) => Err(anyhow!("expected error for {to}, use_secret={use_secret}")),
            Err(_) => Ok(()),
        }
    }
    tokio::try_join!(
        check_address("https://nonexistent.domain.for.demonstration", false),
        check_address("https://nonexistent.domain.for.demonstration", true),
    )?;
    Ok(())
}

#[tokio::test]
async fn very_long_frame() -> Result<()> {
    let _guard = SERIAL_GUARD.lock().await;

    spawn_server(None).await;
    let mut attacker = TcpStream::connect(("localhost", CONTROL_PORT)).await?;
    // Complete the upgrade, then send an oversized frame.
    bore_cli::upgrade::client(&mut attacker, "localhost", "/bore").await?;

    // Slowly send a very long frame.
    for _ in 0..10 {
        let result = attacker.write_all(&[42u8; 100000]).await;
        if result.is_err() {
            return Ok(());
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    panic!("did not exit after a 1 MB frame");
}

#[tokio::test]
async fn half_closed_tcp_stream() -> Result<()> {
    // Check that "half-closed" TCP streams will not result in spontaneous hangups.
    let _guard = SERIAL_GUARD.lock().await;

    spawn_server(None).await;
    let (listener, name) = spawn_client(None).await?;

    let (mut cli, (mut srv, _)) = tokio::try_join!(connect_tunnel(&name), listener.accept())?;
    read_http_head(&mut srv).await?;

    // Send data before half-closing one of the streams.
    let mut buf = b"message before shutdown".to_vec();
    cli.write_all(&buf).await?;

    // Only close the write half of the stream. This is a half-closed stream. In the
    // TCP protocol, it is represented as a FIN packet on one end. The entire stream
    // is only closed after two FINs are exchanged and ACKed by the other end.
    cli.shutdown().await?;

    srv.read_exact(&mut buf).await?;
    assert_eq!(buf, b"message before shutdown");
    assert_eq!(srv.read(&mut buf).await?, 0); // EOF

    // Now make sure that the other stream can still send data, despite
    // half-shutdown on client->server side.
    let mut buf = b"hello from the other side!".to_vec();
    srv.write_all(&buf).await?;
    cli.read_exact(&mut buf).await?;
    assert_eq!(buf, b"hello from the other side!");

    // We don't have to think about CLOSE_RD handling because that's not really
    // part of the TCP protocol, just the POSIX streams API. It is implemented by
    // the OS ignoring future packets received on that stream.

    Ok(())
}
