# netnyan examples

Each example runs on `127.0.0.1` with OS-assigned ports and exits on its own.
CI runs every `examples/*.rs` program on Linux, Windows and macOS.

The examples are available in the Git repository. Run them from the
[repository root](../README.md) in a single terminal.

```sh
cargo run --example tcp_message
```

Replace `tcp_message` with any example name below.
Two examples require optional features.

```sh
cargo run --features log --example logging
cargo run --features tls --example tls_message
```

| Example | What to look for |
| --- | --- |
| [`tcp_message`](tcp_message.rs) | Send a short greeting and receive it with `Connection::receive`. |
| [`tcp_file`](tcp_file.rs) | Stream `Cargo.toml` from disk and verify the copy in memory. |
| [`tcp_trace`](tcp_trace.rs) | Trace escaped bytes on stderr and see how CRLF conversion changes the byte count. |
| [`logging`](logging.rs) | Read structured transfer counts with an application-provided logger. |
| [`broadcast`](broadcast.rs) | Wait for two TCP clients to join, send both the same message and verify the total byte count. |
| [`tls_message`](tls_message.rs) | Verify a loopback TLS server against a test CA and negotiate an application protocol. |
| [`idle_timeout`](idle_timeout.rs) | Keep a partial message when the peer goes idle. |
| [`udp_echo`](udp_echo.rs) | Select the first sender and echo text, empty and binary datagrams using one buffer. |
| [`udp_batch`](udp_batch.rs) | Receive three datagrams from two senders. The empty datagram counts toward the limit. |

The credentials under `tests/fixtures/tls` are public test data. Never trust the test CA system-wide or reuse the example key for a real service.

## License

The files in this directory are licensed under [MIT-0](LICENSE-MIT-0).
