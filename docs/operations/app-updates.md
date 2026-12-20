# Desktop app updates

The Rivet desktop app checks signed JSON manifests over HTTPS. Each build receives its manifest address and trusted Ed25519 public keys at compile time.

A build without both settings turns updates off completely. It sends no update requests and hides the update switch in Preferences.

## Build settings

Set these environment variables before you compile release builds of `crates/rivet`:

| Variable | Required | Description |
| --- | --- | --- |
| `RIVET_UPDATE_URL` | Yes | HTTPS manifest address or template, such as `https://updates.example.com/rivet/{channel}.json`. |
| `RIVET_UPDATE_PUBLIC_KEYS` | Yes | Comma-separated `<key-id>:<base64>` list of 32-byte Ed25519 public keys. |
| `RIVET_DOWNLOAD_PAGE_URL` | No | Fallback HTTPS download page for platforms that do not replace binaries in place. |

If `RIVET_UPDATE_URL` does not contain `{channel}` and does not end with `.json`, Rivet appends `/stable.json` or `/beta.json`.

## Generate a signing key

Caution: Never store a private signing key inside this Git repository. Keep the key offline or in a hardware security module.

1. Run `scripts/sign-update.py keygen` with an output path outside the repository.

```sh
python3 scripts/sign-update.py keygen \
  --out "$HOME/.private/rivet-update-2026.pem" \
  --key-id 2026-main
```

2. Record the printed `<key-id>:<base64>` public key for `RIVET_UPDATE_PUBLIC_KEYS`.
3. Back up the private key file in encrypted storage with restricted access.

Generate keys on a system that supports Unix file permissions. The script refuses private key paths inside the Git repository.
It creates a new file with mode `0600` before it writes any key data.
Use `--force` to replace an existing regular file. The script rejects symbolic links and special files.

## Sign a release manifest

Each manifest lists the release version, channel, expiry time, optional download page, and platform files. Rivet verifies the Ed25519 signature over the exact raw payload bytes before it parses the inner JSON.

Supported artifact keys are:

- `linux-x86_64-appimage` and `linux-aarch64-appimage` for Linux AppImage builds.
- `linux-x86_64-binary` and `linux-aarch64-binary` for user-owned Linux binaries.
- `macos-aarch64` and `macos-x86_64` for macOS builds.
- `windows-x86_64` and `windows-aarch64` for Windows builds.

1. Build and collect the release files on your release machine.
2. Run `scripts/sign-update.py sign` with the private key outside the repository.

```sh
python3 scripts/sign-update.py sign \
  --key "2026-main=$HOME/.private/rivet-update-2026.pem" \
  --version 0.2.0 \
  --channel stable \
  --expires-days 30 \
  --download-page "https://github.com/gordysc/rivet/releases/tag/v0.2.0" \
  --artifact "linux-x86_64-appimage=https://updates.example.com/rivet/Rivet-0.2.0-x86_64.AppImage=target/package/Rivet-0.2.0-x86_64.AppImage" \
  --out /tmp/stable.json
```

3. Verify the signed manifest before you upload it.

```sh
python3 scripts/sign-update.py verify \
  --manifest /tmp/stable.json \
  --pubkey "2026-main:<base64-public-key>"
```

## Host manifests and packages

Serve manifests and packages over HTTPS only. Rivet refuses plain `http://` addresses and refuses every redirect from HTTPS to plain HTTP.

1. Upload the package files to their final HTTPS paths first.
2. Upload `stable.json` (or `beta.json`) after every package file is reachable.
3. Set `Cache-Control: max-age=300` on manifest files so clients see new releases promptly.
4. Set a longer cache header on versioned package files because their URLs are immutable.
5. Re-sign manifests before `expires_at` passes so clients do not reject stale manifests.

Update requests send only a static `User-Agent: Rivet` header. Rivet never sends cookies, tokens, account IDs, or workspace IDs to the update host.

## Rotate signing keys

You can rotate keys without breaking older clients because each build trusts multiple public keys and each manifest holds multiple signatures.

1. Generate the new private key outside the repository with a fresh `--key-id` such as `2027-main`.
2. Add the new public key beside the old key in `RIVET_UPDATE_PUBLIC_KEYS` for the next release build.
3. Sign every manifest with both keys during the overlap window by repeating `--key`.

```sh
python3 scripts/sign-update.py sign \
  --key "2026-main=$HOME/.private/rivet-update-2026.pem" \
  --key "2027-main=$HOME/.private/rivet-update-2027.pem" \
  --version 0.3.0 \
  --channel stable \
  --expires-days 30 \
  --artifact "linux-x86_64-appimage=https://updates.example.com/rivet/Rivet-0.3.0-x86_64.AppImage=target/package/Rivet-0.3.0-x86_64.AppImage" \
  --out /tmp/stable.json
```

4. Retire the old key after active clients have moved to builds that trust the new key.

If a private key leaks, remove its public key from `RIVET_UPDATE_PUBLIC_KEYS` immediately and ship a new release.

## Platform behavior

Rivet downloads verified updates in the background and installs them only after the user presses **Restart to update**.

- **Linux AppImage or user-owned binary:** Rivet verifies the SHA-256 hash and prepares the update in the app folder.
  Rivet requires a hard link to the old binary before it replaces the app.
  If the file system cannot create that link, install the update manually.
  Rivet starts the new copy with the same profile. If startup fails, Rivet tries to restore the old binary.
- **Linux system package (`.deb` or `/usr/bin`):** Rivet does not modify system-owned paths. It tells the user to update through the system package manager.
- **macOS and Windows:** Linux CI cannot verify live macOS bundle signing or Windows in-use binary replacement. On those systems, Rivet verifies the signed manifest and offers the verified download page instead.
