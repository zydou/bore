use std::net::IpAddr;

use anyhow::Result;
use bore_cli::client::Client;
use bore_cli::connect::parse_connect_config;
use bore_cli::proxy::Proxy;
use bore_cli::server::Server;
use bore_cli::shared::CONTROL_PORT;
use clap::{error::ErrorKind, CommandFactory, Parser, Subcommand};

#[derive(Parser, Debug)]
#[clap(author, version, about)]
struct Args {
    #[clap(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Starts a local proxy to the remote server.
    Local {
        /// The local port to expose.
        #[clap(env = "BORE_LOCAL_PORT")]
        local_port: u16,

        /// The local host to expose.
        #[clap(short, long, value_name = "HOST", default_value = "localhost")]
        local_host: String,

        /// Address of the remote server to expose local ports to.
        /// Accepts `host` or `host:port`; defaults to port 443 with `--tls`, else 7835.
        #[clap(short, long, env = "BORE_SERVER")]
        to: String,

        /// Optional port on the remote server to select.
        #[clap(short, long, default_value_t = 0)]
        port: u16,

        /// Optional secret for authentication.
        #[clap(short, long, env = "BORE_SECRET", hide_env_values = true)]
        secret: Option<String>,

        /// Optional HTTP proxy to reach the server, e.g. http://127.0.0.1:8080.
        /// The destination is resolved by the proxy.
        #[clap(long, env = "BORE_PROXY")]
        proxy: Option<String>,

        /// Connect to the server over TLS (e.g. through a TLS-terminating proxy).
        #[clap(long, env = "BORE_TLS")]
        tls: bool,

        /// SNI / certificate hostname to use for TLS, defaults to the `--to` host.
        #[clap(long, env = "BORE_TLS_HOST")]
        tls_host: Option<String>,

        /// HTTP path of the server's control endpoint.
        #[clap(long, env = "BORE_PATH", default_value = bore_cli::upgrade::DEFAULT_PATH)]
        path: String,
    },

    /// Runs the remote proxy server.
    Server {
        /// Minimum accepted TCP port number.
        #[clap(long, default_value_t = 1024, env = "BORE_MIN_PORT")]
        min_port: u16,

        /// Maximum accepted TCP port number.
        #[clap(long, default_value_t = 65535, env = "BORE_MAX_PORT")]
        max_port: u16,

        /// Optional secret for authentication.
        #[clap(short, long, env = "BORE_SECRET", hide_env_values = true)]
        secret: Option<String>,

        /// IP address to bind to, clients must reach this.
        #[clap(long, default_value = "0.0.0.0")]
        bind_addr: IpAddr,

        /// IP address where tunnels will listen on, defaults to --bind-addr.
        #[clap(long)]
        bind_tunnels: Option<IpAddr>,
    },
}

#[tokio::main]
async fn run(command: Command) -> Result<()> {
    match command {
        Command::Local {
            local_host,
            local_port,
            to,
            port,
            secret,
            proxy,
            tls,
            tls_host,
            path,
        } => {
            let proxy = proxy.as_deref().map(Proxy::parse).transpose()?;
            let mut connect = parse_connect_config(&to, CONTROL_PORT, proxy, tls, tls_host);
            connect.path = path;
            let client =
                Client::new(&local_host, local_port, connect, port, secret.as_deref()).await?;
            client.listen().await?;
        }
        Command::Server {
            min_port,
            max_port,
            secret,
            bind_addr,
            bind_tunnels,
        } => {
            let port_range = min_port..=max_port;
            if port_range.is_empty() {
                Args::command()
                    .error(ErrorKind::InvalidValue, "port range is empty")
                    .exit();
            }
            let mut server = Server::new(port_range, secret.as_deref());
            server.set_bind_addr(bind_addr);
            server.set_bind_tunnels(bind_tunnels.unwrap_or(bind_addr));
            server.listen().await?;
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    run(Args::parse().command)
}
