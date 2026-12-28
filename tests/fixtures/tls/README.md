# TLS loopback fixtures

`test-only.key` is a **public test key** shared by the server certificates.
Use these files only for local tests and [benchmarks](../../../benches/README.md#tls).
Never install either CA in a trust store. Tests load the files directly.

| Trust anchor | Server file | Expected result |
| --- | --- | --- |
| `ca.pem` | `localhost.pem` | Valid for `localhost`, `127.0.0.1` and `::1` |
| `chain-root.pem` | `chain.pem` | Valid for `localhost` only, with the included intermediate |
| `chain-root.pem` | `expired.pem` | Expired in 2001 |
| `chain-root.pem` | `future.pem` | Not valid until 2150 |

`malformed.pem` contains invalid PEM data. The CA and intermediate private
keys are not included. Regenerate a whole chain together when replacing it.

Run from the repository root after `cargo fetch --locked`.

```sh
cargo test --frozen --features tls --test tls --test tls_identity
```

On Linux, CI also uses Python 3's standard `ssl` module with OpenSSL as the
other endpoint for TLS 1.2 and 1.3. It checks both roles, SNI, ALPN, data
exchange, orderly shutdown and rejection of a missing intermediate.

```sh
cargo build --frozen --features tls --bin nn
python3 tests/openssl_interop.py target/debug/nn
```
