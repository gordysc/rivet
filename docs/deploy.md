# Deploy Rivet

Run Rivet on a Linux server with Docker Compose. Caddy serves HTTPS and WebSockets. Postgres holds all durable data.

## Requirements

- Install Docker and the Docker Compose plugin.
- Point a domain name to your server on ports 80 and 443.

## Start the server

1. Open the `deploy` directory in your checkout.

   ```sh
   cd deploy
   ```

2. Copy the example environment file.

   ```sh
   cp .env.example .env
   ```

3. Set `RIVET_HOST` in `deploy/.env` to your domain name.
4. Generate a random password for Postgres.

   ```sh
   openssl rand -hex 24
   ```

5. Paste that password into `POSTGRES_PASSWORD` in `deploy/.env`.
6. Generate a second random password for Redis.
7. Paste that password into `REDIS_PASSWORD` in `deploy/.env`.
   Use hex or alphanumeric characters because Compose puts both passwords into connection URLs.
8. Generate a key with `openssl rand -hex 32`.
9. Paste that key into `RIVET_SECRET_KEY` in `deploy/.env`.
   The key encrypts two-factor secrets. Keep a copy of it, but not in the same place as your backups.
10. Start the stack.

    ```sh
    docker compose up -d
    ```

    Compose refuses to start if `RIVET_HOST`, a password or `RIVET_SECRET_KEY` is missing.
11. Check that the server responds over HTTPS.

    ```sh
    curl -fsS "https://chat.example.com/health"
    ```

    The endpoint returns `ok`.

Only Caddy publishes ports. Postgres and Redis stay on an internal Docker network. Caddy listens on the host, terminates TLS and proxies HTTP and `/gateway` WebSockets to the server.

To build the server image from source instead of pulling a release image, run `docker compose up -d --build`.

## Send mail

Rivet mails codes to verify an email address and to reset a password. Until you set a mail server, it writes each message to a file in `/data/mail` and sends nothing.

1. Set `RIVET_SMTP_HOST` and `RIVET_SMTP_FROM` in `deploy/.env`.
2. Set `RIVET_SMTP_USERNAME` and `RIVET_SMTP_PASSWORD` if your mail server needs them.
3. Recreate the server container.

   ```sh
   docker compose up -d server
   ```

## Store files in S3

Rivet keeps uploaded files in `/data/files`, on the `server_data` volume. It can use a bucket in S3, or in a service with the same API, instead.

Choose before people upload files. Rivet does not move files from one place to the other.

1. Set `RIVET_S3_BUCKET` and `RIVET_S3_REGION` in `deploy/.env`.
2. Set `RIVET_S3_ACCESS_KEY` and `RIVET_S3_SECRET_KEY`.
3. Set `RIVET_S3_ENDPOINT` if the bucket is not in Amazon S3.
4. Set `RIVET_S3_PATH_STYLE=true` if your service needs the bucket name in the path.
5. Recreate the server container.

   ```sh
   docker compose up -d server
   ```

## Back up the database and files

Postgres holds every account, workspace, channel and message. The `server_data` volume holds uploaded files, unless you use S3. Redis holds only short-lived notices and presence, so it needs no backup.

1. Dump the database to a compressed file.

   ```sh
   docker compose exec -T postgres pg_dump -U rivet -Fc rivet > "rivet-$(date -u +%Y%m%dT%H%M%SZ).dump"
   ```

2. Copy the uploaded files to a compressed file. Skip this step if you use S3.

   ```sh
   docker compose exec -T server tar -C /data -czf - files > "rivet-files-$(date -u +%Y%m%dT%H%M%SZ).tar.gz"
   ```

3. Copy both files to off-host storage.

Back up the database first. A file that people add between the two steps is then extra, and no message loses its file.

To restore a backup:

1. Stop the Rivet server so nothing writes during the restore.

   ```sh
   docker compose stop server
   ```

2. Restore the dump file into Postgres.

   ```sh
   docker compose exec -T postgres pg_restore -U rivet -d rivet --clean --if-exists < rivet-backup.dump
   ```

3. Put the uploaded files back. Skip this step if you use S3.

   ```sh
   docker compose run --rm -T --no-deps --entrypoint tar server -C /data -xzf - < rivet-files-backup.tar.gz
   ```

4. Start the Rivet server again.

   ```sh
   docker compose start server
   ```

## Upgrade the server

1. Back up the database and files before you upgrade.
2. Set `RIVET_IMAGE` in `deploy/.env` to the new release tag, or keep `:latest`.
3. Pull the new image.

   ```sh
   docker compose pull server
   ```

4. Recreate the server container.

   ```sh
   docker compose up -d server
   ```

The server applies new database migrations automatically on startup. Connected desktop apps reconnect to `/gateway` and catch up from the event log.

## Desktop packages and code signing

Build local packages with `make package/linux`, `make package/macos` or `make package/windows`. Each command runs only on its own operating system and writes files to `target/package/`.

The app icon comes from `docs/assets/logo-flat.png`. After you change the logo, run `scripts/app-icons.sh` and commit the new files in `packaging/icons/`.

In GitHub Actions, pushing a version tag (`v*`) builds the server image and Linux packages. macOS and Windows packages build only when you start the Release workflow by hand and select them.

Rivet does not sign packages yet. Adding signing later needs:

- **macOS**: an Apple Developer ID Application certificate, `codesign` on `Rivet.app`, notarization with `notarytool` and stapling on the `.dmg`.
- **Windows**: an Authenticode code-signing certificate or Azure Trusted Signing, and `signtool` on `rivet.exe`.
- **Linux**: a GPG signing key for `SHA256SUMS` (and an APT repository if you publish `.deb` updates through `apt`).
- **Container image**: keyless signing with Cosign and build provenance attestations in `.github/workflows/release.yml`.
