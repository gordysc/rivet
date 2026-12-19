# Multi-stage build for rivet-server.
#
# Builds only the server binary without any desktop UI libraries, then copies it into a minimal
# Alpine image running as an unprivileged user.

FROM rust:1-alpine3.25 AS builder

# musl-dev provides C headers for `ring`; no Wayland, X11 or xkbcommon libraries are installed.
RUN apk add --no-cache musl-dev ca-certificates

WORKDIR /src

# Optional cap on Cargo's parallelism when building on shared machines.
ARG CARGO_BUILD_JOBS

# Install the exact Rust toolchain requested by rust-toolchain.toml.
COPY rust-toolchain.toml ./
RUN rustup toolchain install --no-self-update

# Copy workspace manifests first so dependency compilation stays cached when only source changes.
COPY Cargo.toml Cargo.lock ./
COPY crates/rivet-core/Cargo.toml crates/rivet-core/Cargo.toml
COPY crates/rivet-server/Cargo.toml crates/rivet-server/Cargo.toml
COPY crates/rivet-cache/Cargo.toml crates/rivet-cache/Cargo.toml
COPY crates/rivet-client/Cargo.toml crates/rivet-client/Cargo.toml
COPY crates/rivet-load/Cargo.toml crates/rivet-load/Cargo.toml
COPY crates/rivet/Cargo.toml crates/rivet/Cargo.toml
COPY crates/rivet-diagnostics/Cargo.toml crates/rivet-diagnostics/Cargo.toml

# Stub workspace members and compile only rivet-server's dependencies into the layer cache.
RUN for crate in crates/*/; do mkdir -p "${crate}src"; done \
    && printf 'pub fn _stub() {}\n' > crates/rivet-core/src/lib.rs \
    && printf 'pub fn _stub() {}\n' > crates/rivet-server/src/lib.rs \
    && printf 'fn main() {}\n' > crates/rivet-server/src/main.rs \
    && printf 'pub fn _stub() {}\n' > crates/rivet-cache/src/lib.rs \
    && printf 'pub fn _stub() {}\n' > crates/rivet-client/src/lib.rs \
    && printf 'fn main() {}\n' > crates/rivet-load/src/main.rs \
    && printf 'pub fn _stub() {}\n' > crates/rivet/src/lib.rs \
    && printf 'fn main() {}\n' > crates/rivet/src/main.rs \
    && printf 'fn main() {}\n' > crates/rivet-diagnostics/src/main.rs \
    && cargo build --release --locked -p rivet-server \
    && cargo clean --release -p rivet-core -p rivet-server \
    && rm -rf crates/rivet-core/src crates/rivet-server/src

# Copy only the crates needed for the server and build the real binary.
COPY crates/rivet-core/src crates/rivet-core/src
COPY crates/rivet-server/src crates/rivet-server/src
COPY crates/rivet-server/migrations crates/rivet-server/migrations

RUN cargo build --release --locked -p rivet-server

FROM alpine:3.25 AS runtime

LABEL org.opencontainers.image.title="rivet-server" \
      org.opencontainers.image.description="Team chat your company runs itself." \
      org.opencontainers.image.source="https://github.com/gordysc/rivet" \
      org.opencontainers.image.licenses="MIT"

RUN apk add --no-cache ca-certificates \
    && addgroup -S -g 10001 rivet \
    && adduser -S -D -H -u 10001 -G rivet rivet \
    && install -d -o rivet -g rivet -m 0700 /data

COPY --from=builder /src/target/release/rivet-server /usr/local/bin/rivet-server

# Listen on all interfaces inside the container so the reverse proxy can reach it.
ENV RIVET_LISTEN=0.0.0.0:7400
# Outgoing mail lands here until an SMTP server is set. Mount a volume on /data to keep it.
ENV RIVET_MAIL_DIR=/data/mail
# Uploaded files live here until an S3 bucket is set. Without a volume on /data, they are lost.
ENV RIVET_FILES=/data/files

EXPOSE 7400
USER rivet

HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD ["sh", "-c", "wget -q -O /dev/null \"http://127.0.0.1:${RIVET_LISTEN##*:}/health\""]

ENTRYPOINT ["/usr/local/bin/rivet-server"]
