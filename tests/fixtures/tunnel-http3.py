# /// script
# requires-python = ">=3.10"
# dependencies = ["aioquic==1.9.2"]
# ///
"""Run from the repository root: uv run tests/fixtures/tunnel-http3.py [cargo options]."""

import asyncio
import ipaddress
import os
import sys
from datetime import datetime, timedelta, timezone

from aioquic.asyncio import QuicConnectionProtocol, serve
from aioquic.h3.connection import H3Connection
from aioquic.h3.events import DataReceived, HeadersReceived
from aioquic.quic.configuration import QuicConfiguration
from aioquic.quic.events import ProtocolNegotiated
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID


class TunnelServer(QuicConnectionProtocol):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.http = None
        self.echo_streams = set()

    def quic_event_received(self, event):
        if isinstance(event, ProtocolNegotiated):
            self.alpn = event.alpn_protocol.encode("ascii")
            self.http = H3Connection(self._quic)
        if self.http is None:
            return
        for frame in self.http.handle_event(event):
            if isinstance(frame, HeadersReceived):
                self.handle_headers(frame.stream_id, dict(frame.headers))
            elif isinstance(frame, DataReceived) and frame.stream_id in self.echo_streams:
                self.http.send_data(frame.stream_id, frame.data, end_stream=frame.stream_ended)
                if frame.stream_ended:
                    self.echo_streams.remove(frame.stream_id)

    def handle_headers(self, stream_id, headers):
        method = headers[b":method"]
        authority = headers[b":authority"]
        if method == b"GET" and headers.get(b":path") == b"/status":
            self.http.send_headers(stream_id, [(b":status", b"200"), (b"x-loopback-alpn", self.alpn)])
            self.http.send_data(stream_id, b"local response", end_stream=True)
        elif method == b"CONNECT" and authority == b"no-headers.test:443":
            return
        elif method == b"CONNECT" and authority in (b"echo.test:443", b"idle.test:443"):
            self.http.send_headers(stream_id, [(b":status", b"200")])
            if authority == b"echo.test:443":
                self.echo_streams.add(stream_id)
        else:
            self.http.send_headers(stream_id, [(b":status", b"407")], end_stream=True)


def server_configuration():
    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Cronet loopback")])
    now = datetime.now(timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - timedelta(minutes=1))
        .not_valid_after(now + timedelta(days=1))
        .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]), critical=False)
        .sign(key, hashes.SHA256())
    )
    return QuicConfiguration(is_client=False, alpn_protocols=["h3"], certificate=cert, private_key=key)


async def main():
    config = server_configuration()
    server = await serve("127.0.0.1", 0, configuration=config, create_protocol=TunnelServer)
    try:
        port = server._transport.get_extra_info("sockname")[1]
        cargo = await asyncio.create_subprocess_exec(
            "cargo", "test", "--locked", "--test", "tunnel_loopback", "--features", "tokio", *sys.argv[1:], "--", "--ignored",
            env={
                **os.environ,
                "CRONET_TEST_PROTOCOL": "h3",
                "CRONET_TEST_PORT": str(port),
                "CRONET_TEST_CA": config.certificate.public_bytes(serialization.Encoding.PEM).decode("ascii"),
            },
        )
        return await cargo.wait()
    finally:
        server.close()


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
