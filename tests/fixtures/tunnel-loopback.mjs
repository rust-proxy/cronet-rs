// Run from the repository root with Node.js and OpenSSL on PATH.
// node tests/fixtures/tunnel-loopback.mjs [cargo test options]
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createSecureServer } from "node:http2";
import { tmpdir } from "node:os";
import { join } from "node:path";

function credentials() {
    const dir = mkdtempSync(join(tmpdir(), "cronet-loopback-"));
    const openssl = (...args) => execFileSync(process.env.OPENSSL || "openssl", args, { cwd: dir });
    try {
        openssl("req", "-new", "-x509", "-nodes", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-days", "1", "-subj", "/CN=Cronet test CA", "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "ca.key", "-out", "ca.pem");
        openssl("req", "-new", "-nodes", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-subj", "/CN=localhost", "-keyout", "server.key", "-out", "server.csr");
        writeFileSync(join(dir, "extensions"), "subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n");
        openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "extensions", "-out", "server.pem");
        return {
            key: readFileSync(join(dir, "server.key")),
            cert: readFileSync(join(dir, "server.pem")),
            ca: readFileSync(join(dir, "ca.pem"), "utf8"),
        };
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
}

const { key, cert, ca } = credentials();
const server = createSecureServer({ key, cert });
server.on("stream", (stream, headers) => {
    const authority = headers[":authority"];
    if (headers[":method"] === "GET" && headers[":path"] === "/status") {
        const session = stream.session;
        // This is the first request on a fresh connection, before any response DATA.
        stream.respond({
            ":status": 200,
            "x-loopback-alpn": session.alpnProtocol,
            "x-connection-window": String(session.state.remoteWindowSize),
            "x-stream-window": String(session.remoteSettings.initialWindowSize),
        });
        stream.end("local response");
    } else if (headers[":method"] === "CONNECT" && authority === "echo.test:443") {
        stream.respond({ ":status": 200 });
        stream.pipe(stream);
    } else if (headers[":method"] === "CONNECT" && authority === "no-headers.test:443") {
        // Leave the handshake pending until canceled.
    } else if (headers[":method"] === "CONNECT" && authority === "idle.test:443") {
        stream.respond({ ":status": 200 });
        // Leave the response open until the client cancels.
    } else {
        stream.respond({ ":status": 407 });
        stream.end();
    }
});

server.listen(0, "127.0.0.1");
await once(server, "listening");
try {
    const cargo = spawn("cargo", ["test", "--locked", "--test", "tunnel_loopback", "--features", "tokio",
        ...process.argv.slice(2), "--", "--ignored"], {
        stdio: "inherit",
        env: { ...process.env, CRONET_TEST_PROTOCOL: "h2", CRONET_TEST_PORT: String(server.address().port), CRONET_TEST_CA: ca },
    });
    const [code] = await once(cargo, "exit");
    process.exitCode = code ?? 1;
} finally {
    server.close();
}
