use std::net::IpAddr;

use anyhow::Result;
use bore_cli::client::Client;
use bore_cli::connect::parse_connect_config;
use bore_cli::proxy::Proxy;
use bore_cli::server::Server;
use clap::{Parser, Subcommand};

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

        /// URL of the remote server, e.g. `https://relay.example.com/bore`.
        /// HTTPS is required; the port defaults to 443 and the path to /bore.
        #[clap(short, long, env = "BORE_SERVER")]
        to: String,

        /// Tunnel name, used as the public subdomain.
        /// A random name is generated if omitted.
        #[clap(short, long, env = "BORE_NAME")]
        name: Option<String>,

        /// Optional secret for authentication.
        #[clap(short, long, env = "BORE_SECRET", hide_env_values = true)]
        secret: Option<String>,

        /// Optional HTTP proxy to reach the server, e.g. http://127.0.0.1:8080.
        /// The destination is resolved by the proxy.
        #[clap(long, env = "BORE_PROXY")]
        proxy: Option<String>,
    },

    /// Runs the remote proxy server.
    Server {
        /// Public domain for tunnels, e.g. `bore.example.com`.
        /// Each tunnel is served at `https://<name>.<domain>`.
        #[clap(long, env = "BORE_DOMAIN")]
        domain: String,

        /// Optional secret for authentication.
        #[clap(short, long, env = "BORE_SECRET", hide_env_values = true)]
        secret: Option<String>,

        /// IP address to bind to, clients must reach this.
        #[clap(long, default_value = "0.0.0.0")]
        bind_addr: IpAddr,
    },
}

#[tokio::main]
async fn run(command: Command) -> Result<()> {
    match command {
        Command::Local {
            local_host,
            local_port,
            to,
            name,
            secret,
            proxy,
        } => {
            let proxy = proxy.as_deref().map(Proxy::parse).transpose()?;
            let connect = parse_connect_config(&to, proxy)?;
            let client = Client::new(
                &local_host,
                local_port,
                connect,
                name.as_deref(),
                secret.as_deref(),
            )
            .await?;
            client.listen().await?;
        }
        Command::Server {
            domain,
            secret,
            bind_addr,
        } => {
            let mut server = Server::new(secret.as_deref(), &domain);
            server.set_bind_addr(bind_addr);
            server.listen().await?;
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    run(Args::parse().command)
}
