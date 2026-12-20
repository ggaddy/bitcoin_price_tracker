FROM docker.io/library/rust:1.100.1-bookworm@sha256:348bbd81d9ca743b08e1093f830fb4c0460cedbf34e99689bb8f68872a33efd8 AS builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends musl-tools cmake \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl
ENV CC_x86_64_unknown_linux_musl=musl-gcc
WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
RUN cargo build --locked --release --target x86_64-unknown-linux-musl \
    && mkdir -p /app/rootfs/etc/ssl/certs \
    && cp /etc/ssl/certs/ca-certificates.crt /app/rootfs/etc/ssl/certs/ca-certificates.crt \
    && printf 'nonroot:x:10001:10001:nonroot:/app:/sbin/nologin\n' > /app/rootfs/etc/passwd \
    && printf 'nonroot:x:10001:\n' > /app/rootfs/etc/group

FROM scratch
COPY --from=builder /app/rootfs/ /
WORKDIR /app
COPY --from=builder /app/target/x86_64-unknown-linux-musl/release/bitcoin_price_tracker /usr/local/bin/bitcoin_price_tracker
USER 10001:10001
EXPOSE 3000
ENV PATH=/usr/local/bin \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    RUST_LOG=info \
    RQLITE_URL=http://127.0.0.1:4001 \
    BIND_ADDRESS=0.0.0.0:3000 \
    LANG=C \
    LC_ALL=C
HEALTHCHECK --interval=30s --timeout=6s --start-period=5s --retries=3 CMD ["/usr/local/bin/bitcoin_price_tracker", "--healthcheck"]
STOPSIGNAL SIGTERM
CMD ["/usr/local/bin/bitcoin_price_tracker"]
