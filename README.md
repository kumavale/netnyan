# <img src="assets/white-meadow.gif" width="64" align="absmiddle" alt=""> netnyan

[![CI](https://github.com/kumavale/netnyan/actions/workflows/ci.yaml/badge.svg)](https://github.com/kumavale/netnyan/actions/workflows/ci.yaml)
[![Crate](https://img.shields.io/crates/v/netnyan.svg)](https://crates.io/crates/netnyan)
[![docs.rs](https://docs.rs/netnyan/badge.svg)](https://docs.rs/netnyan/)
[![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE-MIT)
[![Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE-APACHE)

**netnyan** provides [`nn`](#usage), a netcat-style command-line tool, and a [Rust library](#library-usage). TCP and UDP use only the Rust standard library by default. The optional `tls` feature adds TLS 1.2 and 1.3 over TCP using [rustls](https://github.com/rustls/rustls).

## Installation

### CLI

Install `nn` from [crates.io](https://crates.io/crates/netnyan).

```sh
cargo install netnyan --locked
```

Add `--features tls` for TLS or `--features mio` for event-driven socket
waiting in plain TCP broadcasts. Use `--features tls,mio` for both.

Or build from source and run `nn` locally.

```sh
git clone https://github.com/kumavale/netnyan.git
cd netnyan
cargo build --release --locked
```

### Library

Add `netnyan` to your project's `Cargo.toml`.

```toml
[dependencies]
netnyan = "0.2.0"
```

Optional features can be enabled independently, for example
`netnyan = { version = "0.2.0", features = ["tls", "mio"] }`.
Enable `log` to send [structured diagnostics](https://github.com/kumavale/netnyan/blob/main/examples/logging.rs) to your application's logger.

## Usage

### TCP example

In one terminal, start a listener on the loopback interface.

```sh
nn -ld 127.0.0.1 22222
```

In another terminal, send a message.

```sh
printf 'hello\n' | nn -N 127.0.0.1 22222
```

The first terminal prints `hello` and both commands exit.

### CLI reference

```text
nn [OPTIONS] HOST PORT
nn -l [OPTIONS] [ADDRESS] PORT
nn -l [OPTIONS] [-s ADDRESS] -p PORT

  -l, --listen            Listen on all IPv4 interfaces by default
  -k, --keep-open         Keep listening for more peers
      --broadcast         Send stdin to all concurrent TCP clients with -l
      --max-clients N     Limit concurrent broadcast clients (default: 32)
  -p, --port PORT         Set the listening port
  -s, --bind ADDRESS      Bind the listener to a local address
  -u, --udp               Use UDP (TCP is the default)
  -4, --ipv4              Use only IPv4 addresses
  -6, --ipv6              Use only IPv6 addresses
  -z, --zero              Check a TCP connection without sending data
  -d                      Receive only
  -N                      Close the TCP write half when stdin ends
  -q, --quit-after SEC    Wait up to SEC seconds after stdin ends
  -w, --timeout SEC       Set the connect and idle timeouts in seconds
  -W, --recv-limit N      Stop after receiving N UDP datagrams
      --tls               Enable TLS over TCP (requires the tls feature)
      --cert FILE         Server certificate chain in PEM format
      --key FILE          Server private key in PEM format
      --ca FILE           Trust only this PEM CA bundle
      --server-name NAME  Override the name used for verification and SNI
      --alpn PROTOCOL     Require this application protocol
  -v, --verbose           Show connections on stderr (-vv adds debug logs)
      --trace[=text|hex]  Log plaintext payloads to stderr
      --stats             Report bytes sent and received
```

Run `nn --help` to see all options.

Use `nn -lk --broadcast 127.0.0.1 22222` to send live input to multiple clients.
Replies share stdout and stay private from other clients. Without `-k`, the
listener exits when the last client disconnects. The [broadcast example](https://github.com/kumavale/netnyan/blob/main/examples/broadcast.rs)
shows how to wait for all intended recipients before sending.

With TLS enabled, `nn --tls -vz example.org 443` checks the handshake and server certificate without sending application data. The client uses system trust by default. A TLS listener requires both `--cert` and `--key`.
TLS listeners do not authenticate clients. Anyone who can join a broadcast can receive its live input.

## Library Usage

Start the [TCP listener](#tcp-example) again and run this Rust program in the other terminal to send the same message.

```rust
use netnyan::Client;
use std::io;

fn main() -> io::Result<()> {
    let client = Client::new().shutdown_on_eof(true);
    client.transfer("127.0.0.1:22222", b"hello\n".as_slice(), io::stdout())?;
    Ok(())
}
```

See the [API documentation](https://docs.rs/netnyan/), [runnable examples](https://github.com/kumavale/netnyan/tree/main/examples) and [loopback benchmarks](https://github.com/kumavale/netnyan/blob/main/benches/README.md).

## License

The library and CLI are available under either the [MIT license](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE).
The files in `examples/` are licensed under [MIT-0](https://github.com/kumavale/netnyan/blob/main/examples/LICENSE-MIT-0).
