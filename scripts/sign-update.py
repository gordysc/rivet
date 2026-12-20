#!/usr/bin/env python3
"""Maintainer tool for generating Ed25519 keys and signing Rivet desktop update manifests.

Uses Python's standard library and the `openssl` CLI (OpenSSL 1.1.1+ / 3.x) with no extra Python
packages. Private keys must live outside this Git repository.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import hashlib
import json
import os
import pathlib
import stat
import subprocess
import sys
import tempfile

# RFC 8410 DER SubjectPublicKeyInfo prefix for a 32-byte Ed25519 public key.
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def repo_root() -> pathlib.Path | None:
    """Return the enclosing Git repository root, or None if not in a repository."""
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--show-toplevel"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
        return pathlib.Path(out).resolve() if out else None
    except (OSError, subprocess.CalledProcessError):
        return None


def refuse_path_inside_repo(path: pathlib.Path) -> None:
    """Abort if `path` lies inside the Git repository so private keys are never committed."""
    root = repo_root()
    if root is None:
        return
    resolved = path.expanduser().resolve()
    try:
        resolved.relative_to(root)
    except ValueError:
        return
    sys.exit(
        f"Refused to use private key path inside the Git repository: {resolved}\n"
        "Store the private key in a private folder outside the repository."
    )


def run_openssl(args: list[str], input_bytes: bytes | None = None) -> bytes:
    """Run an `openssl` subcommand and return raw stdout bytes."""
    proc = subprocess.run(
        ["openssl", *args],
        input=input_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        sys.exit(f"openssl {' '.join(args)} failed: {err}")
    return proc.stdout


def extract_raw_pubkey(key_path: pathlib.Path) -> bytes:
    """Extract the 32-byte raw Ed25519 public key from a PEM private key file."""
    der = run_openssl(["pkey", "-in", str(key_path), "-pubout", "-outform", "DER"])
    if len(der) != len(ED25519_SPKI_PREFIX) + 32 or not der.startswith(ED25519_SPKI_PREFIX):
        sys.exit(f"{key_path} is not an Ed25519 private key.")
    return der[len(ED25519_SPKI_PREFIX) :]


def sign_payload(key_path: pathlib.Path, payload_bytes: bytes) -> bytes:
    """Sign exact `payload_bytes` with an Ed25519 PEM private key using OpenSSL `-rawin`."""
    with tempfile.NamedTemporaryFile(prefix="rivet-payload-", delete=False) as tmp:
        tmp.write(payload_bytes)
        tmp_path = pathlib.Path(tmp.name)
    try:
        sig = run_openssl(["pkeyutl", "-sign", "-inkey", str(key_path), "-rawin", "-in", str(tmp_path)])
    finally:
        tmp_path.unlink(missing_ok=True)
    if len(sig) != 64:
        sys.exit(f"Expected a 64-byte Ed25519 signature, got {len(sig)} bytes.")
    return sig


def verify_signature(raw_pubkey: bytes, payload_bytes: bytes, signature: bytes) -> bool:
    """Verify an Ed25519 signature against raw 32-byte public key bytes."""
    spki_der = ED25519_SPKI_PREFIX + raw_pubkey
    with (
        tempfile.NamedTemporaryFile(prefix="rivet-pub-", suffix=".der", delete=False) as pub_f,
        tempfile.NamedTemporaryFile(prefix="rivet-pay-", delete=False) as pay_f,
        tempfile.NamedTemporaryFile(prefix="rivet-sig-", delete=False) as sig_f,
    ):
        pub_f.write(spki_der)
        pay_f.write(payload_bytes)
        sig_f.write(signature)
        pub_path = pathlib.Path(pub_f.name)
        pay_path = pathlib.Path(pay_f.name)
        sig_path = pathlib.Path(sig_f.name)
    try:
        proc = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-keyform",
                "DER",
                "-inkey",
                str(pub_path),
                "-rawin",
                "-in",
                str(pay_path),
                "-sigfile",
                str(sig_path),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        return proc.returncode == 0
    finally:
        pub_path.unlink(missing_ok=True)
        pay_path.unlink(missing_ok=True)
        sig_path.unlink(missing_ok=True)


def sha256_and_size(path: pathlib.Path) -> tuple[str, int]:
    """Compute hex SHA-256 and exact byte length of a local package file."""
    hasher = hashlib.sha256()
    size = 0
    with path.open("rb") as handle:
        while chunk := handle.read(64 * 1024):
            hasher.update(chunk)
            size += len(chunk)
    return hasher.hexdigest(), size


def cmd_keygen(args: argparse.Namespace) -> None:
    """Publish a fresh owner-only file without opening an existing destination for writing."""
    out_path = pathlib.Path(args.out).expanduser()
    if not hasattr(os, "fchmod"):
        sys.exit("Key generation needs owner-only file permissions. Run it on a Unix system.")
    try:
        mode = out_path.lstat().st_mode
    except FileNotFoundError:
        pass
    else:
        if not stat.S_ISREG(mode):
            sys.exit("Choose a regular file for the private key. Rivet refuses links and special files.")
        if not args.force:
            sys.exit("The key file already exists. Pass --force to replace it.")
    refuse_path_inside_repo(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    # A new inode avoids inherited permissions, hard links and existing open file handles.
    fd, temporary = tempfile.mkstemp(dir=out_path.parent)
    try:
        with os.fdopen(fd, "wb") as tmp:
            os.fchmod(fd, stat.S_IRUSR | stat.S_IWUSR)
            if stat.S_IMODE(os.fstat(fd).st_mode) != 0o600:
                sys.exit("This folder cannot protect the key. Choose a folder with Unix permissions.")
            tmp.write(run_openssl(["genpkey", "-algorithm", "ED25519"]))
        if args.force:
            # Replace the directory entry itself, even if a symlink appeared after lstat.
            os.replace(temporary, out_path)
        else:
            # Link fails atomically if another process created the destination first.
            os.link(temporary, out_path)
    finally:
        pathlib.Path(temporary).unlink(missing_ok=True)
    pub_b64 = base64.b64encode(extract_raw_pubkey(out_path)).decode("ascii")
    print(f"Wrote private key to {out_path} (mode 0600).")
    print(f"Public key entry for RIVET_UPDATE_PUBLIC_KEYS:\n{args.key_id}:{pub_b64}")


def cmd_pubkey(args: argparse.Namespace) -> None:
    key_path = pathlib.Path(args.key).expanduser()
    refuse_path_inside_repo(key_path)
    pub_b64 = base64.b64encode(extract_raw_pubkey(key_path)).decode("ascii")
    print(f"{args.key_id}:{pub_b64}")


def cmd_sign(args: argparse.Namespace) -> None:
    if args.expires_days <= 0:
        sys.exit("--expires-days must be positive.")

    keys: list[tuple[str, pathlib.Path]] = []
    for spec in args.key:
        if "=" not in spec:
            sys.exit(f"Invalid --key format {spec!r}; use <key-id>=<path-to-pem>.")
        key_id, raw_path = spec.split("=", 1)
        key_path = pathlib.Path(raw_path).expanduser()
        refuse_path_inside_repo(key_path)
        if not key_path.is_file():
            sys.exit(f"Private key file not found: {key_path}")
        keys.append((key_id.strip(), key_path))

    artifacts: dict[str, dict[str, object]] = {}
    for spec in args.artifact:
        parts = spec.split("=", 2)
        if len(parts) != 3:
            sys.exit(f"Invalid --artifact format {spec!r}; use <target>=<https-url>=<local-file>.")
        target, url, file_str = parts
        if not url.startswith("https://"):
            sys.exit(f"Artifact URL must start with https://: {url}")
        file_path = pathlib.Path(file_str).expanduser()
        if not file_path.is_file():
            sys.exit(f"Artifact file not found: {file_path}")
        digest, size = sha256_and_size(file_path)
        artifacts[target] = {"url": url, "size": size, "sha256": digest}

    now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    expires = now + dt.timedelta(days=args.expires_days)
    payload: dict[str, object] = {
        "schema": 1,
        "version": args.version.lstrip("v"),
        "channel": args.channel,
        "published_at": now.isoformat().replace("+00:00", "Z"),
        "expires_at": expires.isoformat().replace("+00:00", "Z"),
        "artifacts": artifacts,
    }
    if args.download_page:
        if not args.download_page.startswith("https://"):
            sys.exit("--download-page must start with https://.")
        payload["download_page"] = args.download_page
    if args.notes:
        payload["notes"] = args.notes

    payload_bytes = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    signatures = []
    for key_id, key_path in keys:
        sig = sign_payload(key_path, payload_bytes)
        signatures.append({"key_id": key_id, "signature": base64.b64encode(sig).decode("ascii")})

    envelope = {
        "payload": base64.b64encode(payload_bytes).decode("ascii"),
        "signatures": signatures,
    }
    out_path = pathlib.Path(args.out).expanduser()
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(envelope, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote signed manifest to {out_path} with {len(signatures)} signature(s).")


def cmd_verify(args: argparse.Namespace) -> None:
    manifest_path = pathlib.Path(args.manifest).expanduser()
    envelope = json.loads(manifest_path.read_text(encoding="utf-8"))
    payload_bytes = base64.b64decode(envelope["payload"])
    pub_spec = args.pubkey.split(":", 1)[-1].strip()
    raw_pub = base64.b64decode(pub_spec)
    if len(raw_pub) != 32:
        sys.exit("Public key must decode to 32 bytes.")
    for entry in envelope.get("signatures", []):
        sig = base64.b64decode(entry["signature"])
        if len(sig) == 64 and verify_signature(raw_pub, payload_bytes, sig):
            payload = json.loads(payload_bytes.decode("utf-8"))
            print(
                f"Signature valid (key_id={entry.get('key_id', '')}, "
                f"version={payload.get('version')}, channel={payload.get('channel')}, "
                f"expires_at={payload.get('expires_at')})."
            )
            return
    sys.exit("No signature in the manifest matched the given public key.")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Ed25519 keys and sign Rivet update manifests.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_gen = sub.add_parser("keygen", help="Generate a new Ed25519 signing key outside the repository.")
    p_gen.add_argument("--out", required=True, help="Output PEM file path outside this Git repository.")
    p_gen.add_argument("--key-id", default="2026-main", help="Short label for this key during rotation.")
    p_gen.add_argument("--force", action="store_true", help="Replace an existing key file.")
    p_gen.set_defaults(func=cmd_keygen)

    p_pub = sub.add_parser("pubkey", help="Print the base64 public key for RIVET_UPDATE_PUBLIC_KEYS.")
    p_pub.add_argument("--key", required=True, help="Path to an Ed25519 PEM private key outside the repository.")
    p_pub.add_argument("--key-id", default="2026-main", help="Short label for this key.")
    p_pub.set_defaults(func=cmd_pubkey)

    p_sign = sub.add_parser("sign", help="Build and sign an update manifest envelope.")
    p_sign.add_argument(
        "--key",
        action="append",
        required=True,
        help="Signing key as <key-id>=<pem-path>. Repeat to sign with multiple keys during rotation.",
    )
    p_sign.add_argument("--version", required=True, help="Release version (SemVer, for example 0.2.0).")
    p_sign.add_argument("--channel", choices=["stable", "beta"], default="stable", help="Release channel.")
    p_sign.add_argument("--expires-days", type=int, default=30, help="Days until this manifest expires.")
    p_sign.add_argument("--download-page", help="Optional HTTPS release page URL.")
    p_sign.add_argument("--notes", help="Optional short release summary.")
    p_sign.add_argument(
        "--artifact",
        action="append",
        required=True,
        help="Artifact entry as <target>=<https-url>=<local-file>. Repeat for each platform.",
    )
    p_sign.add_argument("--out", required=True, help="Output path for the signed JSON manifest.")
    p_sign.set_defaults(func=cmd_sign)

    p_ver = sub.add_parser("verify", help="Verify a signed manifest against one public key.")
    p_ver.add_argument("--manifest", required=True, help="Path to the signed JSON manifest.")
    p_ver.add_argument("--pubkey", required=True, help="Public key as <key-id>:<base64> or <base64>.")
    p_ver.set_defaults(func=cmd_verify)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
