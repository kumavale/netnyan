# Loopback benchmarks

## Library

Run the benchmarks from the repository root with stable Rust.

```sh
cargo bench --frozen --bench loopback
```

Both peers use the public `netnyan` library on `127.0.0.1` with OS-assigned
ports. The benchmark runs in one process and needs no external server.

| Case | Work per sample | Warm-ups | Samples |
| --- | --- | ---: | ---: |
| TCP one way | Send 8 MiB from client to server | 2 | 21 |
| TCP full duplex | Send 8 MiB in each direction concurrently | 2 | 21 |
| UDP `recv_from` | Echo one 64 B or 1,200 B datagram using owned buffers | 100 | 2,001 per size |
| UDP `recv_from_into` | Echo the same payload sizes using a reusable buffer | 100 | 2,001 per size |

### Reading the results

`n` counts measured samples after warm-up. `p50` is the median elapsed time
and `p95` is the 95th percentile.

- **TCP** measures milliseconds from starting the peer thread on an established
  connection until both transfers finish. Throughput is the total payload in
  both directions divided by the median time. Full duplex counts 16 MiB.
- **UDP** measures round-trip time in microseconds. One thread sends, receives,
  echoes and receives again with one datagram in flight. Both receives use the
  API named in the row.

Socket setup and payload checks happen outside the timed interval. A timeout,
I/O error, incorrect byte count or payload mismatch fails the run. Compare
repeated runs on the same machine under similar load. These numbers include
the local OS network stack and thread scheduling.

`cargo test --frozen` runs each case once to check correctness without a
speed threshold. To run just these checks, use `cargo test --frozen --bench loopback`.

## CLI

Measure the release build of `nn` through its stdin and stdout pipes.
Optionally compare it with OpenBSD netcat or a previous build of `nn`.

```sh
cargo bench --frozen --bench cli
cargo bench --frozen --bench cli -- --compare nc
cargo bench --frozen --bench cli -- --udp --compare nc
```

Each `--compare PROGRAM` adds a client. Each round rotates the client order.
Use `--udp` to run only the UDP cases. The default address is `127.0.0.1`.
Pass `--ipv6` to run on `::1` on hosts with IPv6 loopback support.

### UDP round-trip time

The benchmark starts one client per program, size and session with
`-n -u -W COUNT HOST PORT`. It sends one 64 B or 1,200 B packet at a
time and measures from the stdin write through the local peer's echo to
the stdout read. Each packet contains a sequence number. The benchmark
checks the datagram size and payload in both directions and reports the
median and p95 in microseconds over 2,001 samples after 100 warm-ups.
Lower values are faster.

The default uses a single session. To check how much the result depends
on the specific sockets or processes, distribute the same 100 warm-ups
and 2,001 timed round trips across fresh sessions. Each session starts
new clients on OS-assigned ports. Startup and shutdown are excluded.
`--udp-sessions` accepts 1 to 100 so every session gets a warm-up.
For example, 23 sessions give 87 timed round trips each.
To include idle timeout tracking, pass `--udp-timeout SECONDS`. This sets
`-w` on every UDP client. The default leaves the idle timeout disabled.

```sh
cargo bench --frozen --bench cli -- --udp --udp-sessions 23 --compare nc
cargo bench --frozen --bench cli -- --udp --udp-sessions 23 --udp-timeout 5 --compare nc
cargo bench --frozen --bench cli -- --udp --ipv6 --udp-sessions 23 --compare nc
```

### TCP throughput

TCP clients must accept `-n -N HOST PORT`. After two warm-ups, the
benchmark reports the median and p95 over 63 samples per client and case.

- **send** transfers 8 MiB from stdin to a local TCP peer.
- **duplex** transfers 8 MiB each way concurrently, counting 16 MiB total.

Each sample uses a fresh connection and exchanges one byte each way before
timing. The clock covers the transfer through the pipes and TCP socket.
Process startup, connection setup, EOF handling and byte checks are excluded.
Pipe capacity and system load can affect results. Compare clients in the
same run on the same machine.

`cargo test --frozen --bench cli` checks all four cases once using only `nn`.

## TLS

Run the TLS 1.3 benchmarks on IPv4 loopback with the
[test certificates](../tests/fixtures/tls/README.md). Run `cargo fetch --locked`
first if the optional TLS dependencies are missing from the local cache.

```sh
cargo bench --frozen --features tls --bench tls
```

| Case | Timed work per sample | Warm-ups | Samples |
| --- | --- | ---: | ---: |
| Client handshake | Negotiate TLS and verify the server certificate and ALPN | 5 | 101 |
| Library RTT | Echo one 64 B or 1,200 B message on an established connection | 100 | 2,001 per size |
| Library send / duplex | Transfer 8 MiB one way or 8 MiB each way through EOF | 2 | 21 per case |
| CLI send / duplex | Transfer the same payloads between two `nn` processes | 2 | 63 per case |

The handshake uses the client's `handshake_duration` on a fresh connection.
TCP setup and loading credentials are excluded. RTT includes the local pipes
that drive the two relays, with one message in flight at a time. Both report
p50 and p95 in microseconds.

Bulk transfer timing starts after the handshake. The library measurement
includes peer thread startup and shutdown. The CLI measurement starts after
a one-byte exchange in each direction and ends before EOF. It includes
stdin and stdout pipes on **both** peers. The plain TCP CLI benchmark uses
a single child process, so the two rates include different amounts of pipe I/O.
Throughput uses the median time and counts 16 MiB of plaintext for duplex.

`cargo test --frozen --features tls --bench tls` runs each case once, checking
negotiation, payloads and completion without a speed threshold. The same
checks run as part of `cargo test --frozen --all-features` in CI.

## TCP broadcast

```sh
cargo bench --frozen --bench broadcast
cargo bench --frozen --features mio --bench broadcast
cargo bench --frozen --features tls --bench broadcast
```

Compare the first two commands to measure standard library and `mio`
socket waiting for plain TCP. The third also measures TLS 1.3 with
certificate verification on each connection. The benchmark uses
`BroadcastServer` on IPv4 loopback with 1, 2, 4, 8, 16 and 32 clients.
All clients must join before the first sample. Connections stay open across
samples, so setup and handshakes are excluded.

| Payload per client | Measurement | Warm-ups | Samples |
| --- | --- | ---: | ---: |
| 64 B and 1,200 B | Time to reach every reader | 10 | 201 per size |
| 8 MiB | Time to reach every reader and aggregate MiB/s | 2 | 11 |

The timer starts at the server input pipe write and ends when the last
reader has checked the full payload. This includes local scheduling, pipe
I/O and byte comparisons. Aggregate throughput counts one copy per client,
so a 32-client sample delivers 256 MiB. On Linux the benchmark also reports
process RSS and thread count from `/proc/self/status` at admission, before
starting the client reader threads. The snapshot includes the benchmark
itself, client sockets and memory retained from earlier cases.

Plain TCP shares up to two workers across all sockets. TLS uses a separate
worker for each connection. Alternate the run order when comparing builds.

The `client to server` cases time a 64 B plain TCP socket write through
the server's output pipe read, with one message in flight. After 10 warm-ups,
one client sends 201 consecutive messages. A separate run rotates through
32 clients for 65 samples, pausing 25 ms before each message to let the
workers go idle. The pause is excluded from the measurement.

A separate three-client check holds the last socket open without reading.
Both other clients must receive all 8 MiB and only the stalled one may be
evicted. For plain TCP the first and last clients share a worker.
The reported duration is a single observation.

CI runs every case once through `cargo test --frozen --all-features`.
For 8 MiB transfers, the test waits for all healthy readers to verify each
512 KiB block before sending the next. This keeps their queues below the
slow-client limit on busy runners. `cargo bench` streams all 8 MiB in one go.
