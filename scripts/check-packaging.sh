#!/usr/bin/env bash
# Verifies the server container image, the deploy/ TLS stack and the Linux desktop packages.
#
# Intended for CI on Linux. Builds the server image unless RIVET_IMAGE is already set, brings up
# deploy/compose.yaml on spare localhost ports, verifies HTTPS /health, sign-up, /gateway WebSocket
# and persistence across restart, then builds and inspects the Linux packages.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

work=$(mktemp -d)
project="rivet-pkg-ci-$$"
env_file="$work/deploy.env"
stack_started=0

cleanup() {
  if [ "$stack_started" -eq 1 ]; then
    docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml down --volumes --remove-orphans >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

# 1. Verify Compose refuses to start with the empty passwords and key from deploy/.env.example.
if docker compose --env-file deploy/.env.example -f deploy/compose.yaml config >/dev/null 2>&1; then
  echo "deploy/compose.yaml accepted empty passwords from deploy/.env.example." >&2
  exit 1
fi

image=${RIVET_IMAGE:-rivet-server:ci}
if [ -z "${RIVET_IMAGE:-}" ]; then
  docker build -t "$image" .
fi

http_port=${RIVET_TEST_HTTP_PORT:-18080}
https_port=${RIVET_TEST_HTTPS_PORT:-18443}
pg_pass=$(openssl rand -hex 24)
redis_pass=$(openssl rand -hex 24)

cat > "$env_file" <<ENV
RIVET_HOST=localhost
POSTGRES_PASSWORD=${pg_pass}
REDIS_PASSWORD=${redis_pass}
RIVET_SECRET_KEY=$(openssl rand -hex 32)
RIVET_IMAGE=${image}
RIVET_HTTP_PORT=${http_port}
RIVET_HTTPS_PORT=${https_port}
RIVET_LOG=info,sqlx=warn
RIVET_LOG_JSON=true
ENV

docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml config >/dev/null

# 2. Start the production Compose stack on spare ports.
stack_started=1
docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml up --detach --wait

# Postgres, Redis and the server must not publish host ports.
for svc in postgres redis server; do
  ports=$(docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml ps --format json "$svc" \
    | python3 -c 'import json, sys; raw = sys.stdin.read().strip(); items = json.loads(raw) if raw.startswith("[") else [json.loads(l) for l in raw.splitlines() if l.strip()]; print(sum(len(d.get("Publishers") or []) for d in items))')
  if [ "$ports" != "0" ]; then
    echo "Service $svc unexpectedly published host ports." >&2
    exit 1
  fi
done

# Extract Caddy's local root CA certificate so TLS verification checks the real certificate chain.
ca_cert="$work/caddy-root.crt"
for _ in $(seq 1 30); do
  if docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml exec -T caddy \
      cat /data/caddy/pki/authorities/local/root.crt > "$ca_cert" 2>/dev/null && [ -s "$ca_cert" ]; then
    break
  fi
  sleep 1
done
if [ ! -s "$ca_cert" ]; then
  echo "Timed out waiting for Caddy's local TLS root certificate." >&2
  docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml logs >&2
  exit 1
fi

# 3. Verify /health, account sign-up, workspace creation and /gateway WebSocket over TLS.
token_file="$work/token"
python3 - "$https_port" "$ca_cert" "$token_file" <<'PY'
import base64
import hashlib
import json
import os
import socket
import ssl
import struct
import sys
import time
import urllib.error
import urllib.request

port = int(sys.argv[1])
ca_cert = sys.argv[2]
token_file = sys.argv[3]
base = f"https://localhost:{port}"
ctx = ssl.create_default_context(cafile=ca_cert)

def request(method, path, body=None, headers=None):
    hdrs = dict(headers or {})
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=hdrs, method=method)
    with urllib.request.urlopen(req, context=ctx, timeout=15) as resp:
        return resp.status, resp.read().decode("utf-8")

# Wait for Caddy to serve TLS on /health.
last_err = None
for _ in range(45):
    try:
        status, text = request("GET", "/health")
        if status == 200 and text == "ok":
            last_err = None
            break
    except Exception as exc:
        last_err = exc
    time.sleep(1)
if last_err is not None:
    raise SystemExit(f"Health check failed: {last_err}")

# Sign up an account through the proxy.
status, raw = request(
    "POST",
    "/api/accounts.signUp",
    {"email": "ci@example.com", "name": "CI Test", "password": "correct horse battery staple"},
)
assert status == 200, f"signUp status {status}"
session = json.loads(raw)
token = session["token"]
assert session["account"]["email"] == "ci@example.com"

# Create a workspace so we can open the workspace gateway WebSocket.
auth = {"Authorization": f"Bearer {token}"}
status, raw = request("POST", "/api/workspaces.create", {"name": "Acme", "org_id": None}, headers=auth)
assert status == 200, f"workspaces.create status {status}"
workspace_id = json.loads(raw)["workspace"]["id"]

# Two-factor setup works only when the server got its secret key.
status, _ = request("POST", "/api/accounts.startTwoFactor", {}, headers=auth)
assert status == 200, f"accounts.startTwoFactor status {status}"

# Open a TLS WebSocket to /gateway and verify the Hello -> Ready handshake.
ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
expected_accept = base64.b64encode(
    hashlib.sha1((ws_key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
).decode("ascii")

raw_sock = socket.create_connection(("127.0.0.1", port), timeout=15)
tls_sock = ctx.wrap_socket(raw_sock, server_hostname="localhost")
try:
    handshake = (
        "GET /gateway HTTP/1.1\r\n"
        "Host: localhost\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {ws_key}\r\n"
        "Sec-WebSocket-Version: 13\r\n"
        f"Authorization: Bearer {token}\r\n"
        f"rivet-workspace: {workspace_id}\r\n"
        "\r\n"
    ).encode("ascii")
    tls_sock.sendall(handshake)

    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = tls_sock.recv(4096)
        if not chunk:
            raise SystemExit("WebSocket closed before handshake completed")
        buf += chunk
    head, buf = buf.split(b"\r\n\r\n", 1)
    lines = head.decode("iso-8859-1").split("\r\n")
    assert lines[0].startswith("HTTP/1.1 101"), f"unexpected WebSocket status: {lines[0]}"
    hdr_map = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            hdr_map[k.strip().lower()] = v.strip()
    assert hdr_map.get("sec-websocket-accept") == expected_accept, "WebSocket accept mismatch"

    # Send masked ClientFrame::Hello.
    payload = b'{"type":"hello","seq":0}'
    mask = os.urandom(4)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    tls_sock.sendall(bytes([0x81, 0x80 | len(payload)]) + mask + masked)

    def recv_exact(n):
        global buf
        while len(buf) < n:
            chunk = tls_sock.recv(4096)
            if not chunk:
                raise SystemExit("WebSocket closed before Ready frame")
            buf += chunk
        out, buf = buf[:n], buf[n:]
        return out

    while True:
        b0, b1 = recv_exact(2)
        opcode = b0 & 0x0F
        length = b1 & 0x7F
        if length == 126:
            length = struct.unpack("!H", recv_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", recv_exact(8))[0]
        frame_mask = recv_exact(4) if (b1 & 0x80) else None
        data = recv_exact(length)
        if frame_mask is not None:
            data = bytes(b ^ frame_mask[i % 4] for i, b in enumerate(data))
        if opcode == 1:
            msg = json.loads(data.decode("utf-8"))
            # Position 0 asks for everything since the workspace began, so its events come first.
            if msg.get("type") == "event":
                continue
            assert msg.get("type") == "ready", f"unexpected gateway frame: {msg.get('type')}"
            break
finally:
    tls_sock.close()

with open(token_file, "w", encoding="utf-8") as fh:
    fh.write(token)
print("TLS /health, accounts.signUp, workspaces.create and /gateway WebSocket succeeded.")
PY

# Without a mail server, the sign-up's verification message lands in the data volume.
mail_found=0
for _ in $(seq 1 15); do
  if docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml exec -T server \
      sh -c 'ls /data/mail/*.eml' >/dev/null 2>&1; then
    mail_found=1
    break
  fi
  sleep 1
done
if [ "$mail_found" -ne 1 ]; then
  echo "The server didn't write the sign-up message to /data/mail." >&2
  exit 1
fi

# 4. Restart the stack and verify data survives in Postgres.
docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml restart
python3 - "$https_port" "$ca_cert" "$token_file" <<'PY'
import json
import ssl
import sys
import time
import urllib.request

port = int(sys.argv[1])
ca_cert = sys.argv[2]
with open(sys.argv[3], encoding="utf-8") as fh:
    token = fh.read().strip()

base = f"https://localhost:{port}"
ctx = ssl.create_default_context(cafile=ca_cert)

last_err = None
for _ in range(45):
    try:
        req = urllib.request.Request(
            base + "/api/accounts.me",
            data=b"{}",
            headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, context=ctx, timeout=15) as resp:
            if resp.status == 200:
                me = json.loads(resp.read().decode("utf-8"))
                assert me["account"]["email"] == "ci@example.com"
                assert any(w["workspace"]["name"] == "Acme" for w in me["workspaces"])
                last_err = None
                break
    except Exception as exc:
        last_err = exc
    time.sleep(1)

if last_err is not None:
    raise SystemExit(f"Persistence check failed after restart: {last_err}")
print("Data persisted across stack restart.")
PY

# Take down the compose stack before building desktop packages to free memory.
docker compose -p "$project" --env-file "$env_file" -f deploy/compose.yaml down --volumes --remove-orphans
stack_started=0

# 5. Build Linux desktop packages and inspect their contents.
make package/linux

target=${CARGO_TARGET_DIR:-target}
pkg_dir=$(cd "$target/package" && pwd)
ls -lh "$pkg_dir"

tarball=$(find "$pkg_dir" -maxdepth 1 -name 'rivet-*-linux-*.tar.gz' | head -n 1)
deb=$(find "$pkg_dir" -maxdepth 1 -name 'rivet_*_*.deb' | head -n 1)
appimage=$(find "$pkg_dir" -maxdepth 1 -name 'Rivet-*-*.AppImage' | head -n 1)

for file in "$tarball" "$deb" "$appimage"; do
  if [ -z "$file" ] || [ ! -s "$file" ]; then
    echo "Expected package file is missing or empty." >&2
    exit 1
  fi
done

tar_list=$(tar -tzf "$tarball")
for expected in bin/rivet share/applications/dev.rivet.Rivet.desktop share/icons/hicolor/scalable/apps/dev.rivet.Rivet.svg LICENSE THIRD_PARTY_NOTICES.md; do
  grep -q "/${expected}$" <<< "$tar_list" || { echo "Tarball is missing ${expected}." >&2; exit 1; }
done
mkdir -p "$work/tar"
tar -xzf "$tarball" -C "$work/tar"
test -x "$work"/tar/rivet-*/bin/rivet

dpkg-deb --info "$deb"
deb_list=$(dpkg-deb --contents "$deb")
for expected in ./usr/bin/rivet ./usr/share/applications/dev.rivet.Rivet.desktop ./usr/share/icons/hicolor/scalable/apps/dev.rivet.Rivet.svg ./usr/share/doc/rivet/copyright; do
  grep -qF "$expected" <<< "$deb_list" || { echo "Debian package is missing ${expected}." >&2; exit 1; }
done
mkdir -p "$work/deb"
dpkg-deb -x "$deb" "$work/deb"
test -x "$work/deb/usr/bin/rivet"

mkdir -p "$work/appimage"
(
  cd "$work/appimage"
  APPIMAGE_EXTRACT_AND_RUN=1 "$appimage" --appimage-extract >/dev/null
)
test -x "$work/appimage/squashfs-root/AppRun"
test -x "$work/appimage/squashfs-root/usr/bin/rivet"
test -f "$work/appimage/squashfs-root/dev.rivet.Rivet.desktop"
test -f "$work/appimage/squashfs-root/dev.rivet.Rivet.svg"

# Non-Linux package scripts must fail cleanly on Linux.
if scripts/package-macos.sh >/dev/null 2>&1; then
  echo "package-macos.sh unexpectedly succeeded on Linux." >&2
  exit 1
fi
if scripts/package-windows.sh >/dev/null 2>&1; then
  echo "package-windows.sh unexpectedly succeeded on Linux." >&2
  exit 1
fi

echo "All packaging checks succeeded."
