# bore

[![Build status](https://img.shields.io/github/actions/workflow/status/ekzhang/bore/ci.yml)](https://github.com/ekzhang/bore/actions)
[![Crates.io](https://img.shields.io/crates/v/bore-cli.svg)](https://crates.io/crates/bore-cli)

A modern, simple TCP tunnel in Rust that exposes local ports to a remote server, bypassing standard NAT connection firewalls. **That's all it does: no more, and no less.**

![Video demo](https://i.imgur.com/vDeGsmx.gif)

```shell
# Installation (requires Rust, see alternatives below)
cargo install --git https://github.com/zydou/bore bore-cli

# On your local machine
bore local 8000 --to https://bore.example.com/bore --name my-app
```

This will expose your local port at `localhost:8000` to the public internet at `https://my-app.bore.example.com`. Omit `--name` to get a random tunnel name.

Similar to [localtunnel](https://github.com/localtunnel/localtunnel) and [ngrok](https://ngrok.io/), except `bore` is intended to be a highly efficient, unopinionated tool for forwarding TCP traffic that is simple to install and easy to self-host, with no frills attached.

(`bore` totals about 400 lines of safe, async Rust code and is trivial to set up — just run a single binary for the client and server.)

## Installation

### macOS

`bore` is packaged as a Homebrew core formula.

```shell
brew install bore-cli
```

### Linux

#### Arch Linux

`bore` is available in the AUR as `bore`.

```shell
yay -S bore # or your favorite AUR helper
```

#### Gentoo Linux

`bore` is available in the [gentoo-zh](https://github.com/microcai/gentoo-zh) overlay.

```shell
sudo eselect repository enable gentoo-zh
sudo emerge --sync gentoo-zh
sudo emerge net-proxy/bore
```

### Binary Distribution

The easiest way to install bore is from prebuilt binaries. Each push to `main` publishes a `nightly` release with Linux and macOS builds (amd64/arm64), and every `v*` tag publishes a versioned release. Just download the archive for your platform and move the `bore` executable into a folder on your PATH.

### Cargo

You also can build `bore` from source using [Cargo](https://doc.rust-lang.org/cargo/), the Rust package manager. This command installs the `bore` binary at a user-accessible path.

```shell
cargo install --git https://github.com/zydou/bore bore-cli
```

### Docker

The `nightly` and versioned Docker images are built from the published x86_64 musl binary and run it in a minimal distroless container.

```shell
docker run -it --init --rm --network host ghcr.io/zydou/bore:nightly server --domain bore.example.com
```

## Detailed Usage

This section describes detailed usage for the `bore` CLI command.

### Local Forwarding

You can forward a port on your local machine by using the `bore local` command. This takes a positional argument, the local port to forward, as well as a mandatory `--to` option with the URL of the remote server:

```shell
bore local 5000 --to https://relay.example.com/bore --name my-app
```

The server assigns the tunnel a name, which becomes its public subdomain: `https://my-app.bore.example.com`. If you omit `--name`, the server generates a random one. Passing `--local-host` allows you to expose a different host on your local area network besides the loopback address `localhost`.

The full options are shown below.

```shell
Starts a local proxy to the remote server

Usage: bore local [OPTIONS] --to <TO> <LOCAL_PORT>

Arguments:
  <LOCAL_PORT>  The local port to expose [env: BORE_LOCAL_PORT=]

Options:
  -l, --local-host <HOST>  The local host to expose [default: localhost]
  -t, --to <TO>            URL of the remote server, e.g. https://relay.example.com/bore [env: BORE_SERVER=]
  -n, --name <NAME>        Tunnel name, used as the public subdomain [env: BORE_NAME]
  -s, --secret <SECRET>    Optional secret for authentication [env: BORE_SECRET]
      --proxy <PROXY>      Optional HTTP proxy to reach the server [env: BORE_PROXY]
  -h, --help               Print help
```

The server URL must use `https://`; the port defaults to 443 and the path to `/bore`. After connecting, the client prints the public URL of the tunnel.

### Behind a TLS Reverse Proxy

The control connection starts as an HTTP/1.1 upgrade request (`GET /bore` with `Upgrade: bore`), and the server replies with `101 Switching Protocols`. Because it is an ordinary HTTP request, the server can run behind a reverse proxy and does not need its control port exposed to the internet.

Tunnel traffic is routed by hostname. The server listens on a second internal port (7836) and maps the subdomain of each request to the tunnel with that name, so the reverse proxy only forwards the wildcard domain and keeps the original `Host` header:

```caddyfile
relay.example.com {
    handle /bore {
        reverse_proxy bore:7835
    }
}

*.bore.example.com {
    reverse_proxy bore:7836 {
        # Each request carries the tunnel name in its Host header, so a pooled
        # upstream connection must not be reused across different tunnels.
        transport http {
            keepalive off
        }
    }
}
```

The server is started with the public domain so it can tell clients their URL:

```shell
bore server --domain bore.example.com
```

Certificates are validated against the system trust store, and `--proxy` routes the connection through an HTTP `CONNECT` proxy.

### Self-Hosting

As mentioned in the startup instructions, there is a public instance of the `bore` server running at `bore.pub`. However, if you want to self-host `bore` on your own network, you can do so with the following command:

```shell
bore server --domain bore.example.com
```

That's all it takes! After the server starts running at a given address, you can then update the `bore local` command with option `--to <URL>` to forward a local port to this remote server.

The full options for the `bore server` command are shown below.

```shell
Runs the remote proxy server

Usage: bore server [OPTIONS] --domain <DOMAIN>

Options:
      --domain <DOMAIN>          Public domain for tunnels, e.g. bore.example.com [env: BORE_DOMAIN=]
  -s, --secret <SECRET>          Optional secret for authentication [env: BORE_SECRET]
      --bind-addr <BIND_ADDR>    IP address to bind to, clients must reach this [default: 0.0.0.0]
  -h, --help                     Print help
```

## Protocol

There is an implicit _control port_ at `7835`, used for creating new connections on demand. Every connection to it starts with an HTTP/1.1 upgrade request (`GET /bore` with `Upgrade: bore`), which the server answers with `101 Switching Protocols`; the byte stream after that carries the control protocol. At initialization, the client sends a "Hello" message with the requested tunnel name (or none, to get a random name), and the server responds with the assigned name and public URL.

Tunnel traffic arrives on a second internal port, `7836`, forwarded by the reverse proxy with the original `Host` header. The server reads the request head, maps the hostname `<name>.<domain>` to the client that owns that tunnel, generates a secure [UUID](https://en.wikipedia.org/wiki/Universally_unique_identifier), and sends it to the client. The client then opens a separate control connection to the server and sends an "Accept" message containing the UUID on that stream. The server replays the request head and proxies the two connections between each other.

For correctness reasons and to avoid memory leaks, incoming connections are only stored by the server for up to 10 seconds before being discarded if the client does not accept them.

## Authentication

On a custom deployment of `bore server`, you can optionally require a _secret_ to prevent the server from being used by others. The protocol requires clients to verify possession of the secret on each TCP connection by answering random challenges in the form of HMAC codes. (This secret is only used for the initial handshake, and no further traffic is encrypted by default.)

```shell
# on the server
bore server --secret my_secret_string

# on the client
bore local <LOCAL_PORT> --to <URL> --secret my_secret_string
```

If a secret is not present in the arguments, `bore` will also attempt to read from the `BORE_SECRET` environment variable.

## Acknowledgements

Created by Eric Zhang ([@ekzhang1](https://twitter.com/ekzhang1)). Licensed under the [MIT license](LICENSE).

The author would like to thank the contributors and maintainers of the [Tokio](https://tokio.rs/) project for making it possible to write ergonomic and efficient network services in Rust.
