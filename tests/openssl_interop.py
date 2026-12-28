"""Local OpenSSL interoperability checks for the TLS-enabled nn binary (Linux)."""

from contextlib import contextmanager
from pathlib import Path
import select
import socket
import ssl
import subprocess
import sys
import tempfile
import unittest


HOST = "127.0.0.1"
FIXTURES = Path(__file__).resolve().parent / "fixtures" / "tls"
KEY = FIXTURES / "test-only.key"
CHAIN = FIXTURES / "chain.pem"
ROOT = FIXTURES / "chain-root.pem"
ALPN = "netnyan/1"
LIMIT = 8
VERSIONS = (ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3)


@contextmanager
def process(*args):
    with subprocess.Popen(
        [NN, "--tls", "-nw5", "--alpn", ALPN, *args],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as child:
        try:
            yield child
        finally:
            if child.poll() is None:
                child.kill()


def context(role, version):
    ctx = ssl.SSLContext(role)
    ctx.minimum_version = ctx.maximum_version = version
    ctx.set_alpn_protocols([ALPN])
    return ctx


class Interop(unittest.TestCase):
    def exchange(self, child, peer):
        self.assertEqual(peer.selected_alpn_protocol(), ALPN)
        child.stdin.write(b"request\0")
        child.stdin.close()
        child.stdin = None
        with peer.makefile("rb") as source:
            self.assertEqual(source.read(8), b"request\0")
        peer.sendall(b"reply\xff")
        peer.unwrap().close()  # Require nn to return close_notify.
        output, log = child.communicate(timeout=LIMIT)
        self.assertEqual(child.returncode, 0, log)
        self.assertEqual(output, b"reply\xff")

    def test_nn_server(self):
        for version in VERSIONS:
            with self.subTest(version=version.name):
                ctx = context(ssl.PROTOCOL_TLS_CLIENT, version)
                ctx.load_verify_locations(cafile=ROOT)
                ctx.verify_flags |= ssl.VERIFY_X509_STRICT
                with process("-lv", "--cert", CHAIN, "--key", KEY, HOST, "0") as child:
                    self.assertTrue(select.select([child.stderr], [], [], LIMIT)[0])
                    ready = child.stderr.readline()
                    self.assertTrue(ready.startswith(b"Listening on 127.0.0.1 "), ready)
                    port = int(ready.split()[-1])
                    with socket.create_connection((HOST, port), timeout=LIMIT) as raw:
                        with ctx.wrap_socket(raw, server_hostname="localhost") as peer:
                            self.exchange(child, peer)

    def test_nn_client_sni_and_ip(self):
        for version in VERSIONS:
            for name in ("localhost", None):
                with self.subTest(version=version.name, name=name):
                    cert = CHAIN if name else FIXTURES / "localhost.pem"
                    ca = ROOT if name else FIXTURES / "ca.pem"
                    ctx = context(ssl.PROTOCOL_TLS_SERVER, version)
                    ctx.load_cert_chain(cert, KEY)
                    observed = []
                    ctx.sni_callback = lambda sock, host, context: observed.append(host)
                    args = ["--server-name", name] if name else []
                    with socket.create_server((HOST, 0)) as listener:
                        listener.settimeout(LIMIT)
                        port = str(listener.getsockname()[1])
                        with process("--ca", ca, *args, HOST, port) as child:
                            raw, _ = listener.accept()
                            raw.settimeout(LIMIT)
                            with ctx.wrap_socket(raw, server_side=True) as peer:
                                self.exchange(child, peer)
                            self.assertEqual(observed, [name])

    def test_missing_intermediate_stops_before_application_data(self):
        with tempfile.TemporaryDirectory() as directory:
            leaf = Path(directory) / "leaf.pem"
            end = b"-----END CERTIFICATE-----"
            leaf.write_bytes(CHAIN.read_bytes().split(end, 1)[0] + end + b"\n")
            ctx = context(ssl.PROTOCOL_TLS_SERVER, ssl.TLSVersion.TLSv1_3)
            ctx.load_cert_chain(leaf, KEY)
            with socket.create_server((HOST, 0)) as listener:
                listener.settimeout(LIMIT)
                port = str(listener.getsockname()[1])
                with process("--ca", ROOT, "--server-name", "localhost",
                             "-vv", "--trace", HOST, port) as child:
                    child.stdin.write(b"private input")
                    child.stdin.flush()
                    raw, _ = listener.accept()
                    raw.settimeout(LIMIT)
                    with raw, self.assertRaises(ssl.SSLError):
                        ctx.wrap_socket(raw, server_side=True).close()
                    output, log = child.communicate(timeout=LIMIT)
                    self.assertEqual(child.returncode, 1, log)
                    self.assertEqual(output, b"")
                    self.assertIn(b"UnknownIssuer", log)
                    self.assertNotIn(b"private input", log)
                    self.assertNotIn(b"Connected to", log)


if __name__ == "__main__":
    NN = Path(sys.argv.pop(1)).resolve()
    print(ssl.OPENSSL_VERSION, flush=True)
    unittest.main(verbosity=2)
