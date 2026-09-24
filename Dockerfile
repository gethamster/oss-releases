FROM rust:1.98-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git curl gnupg && \
    echo "deb [signed-by=/usr/share/keyrings/cloud.google.gpg] https://packages.cloud.google.com/apt cloud-sdk main" > /etc/apt/sources.list.d/google-cloud-sdk.list && \
    curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg | gpg --dearmor -o /usr/share/keyrings/cloud.google.gpg && \
    apt-get update && apt-get install -y --no-install-recommends google-cloud-cli && \
    rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/releases /usr/local/bin/releases
RUN groupadd --gid 10001 releases && useradd --uid 10001 --gid 10001 --no-create-home releases && \
    mkdir -p /var/lib/releases && chown 10001:10001 /var/lib/releases
USER 10001:10001
ENV RELEASES_BIND=0.0.0.0:8082 RELEASES_DB=/var/lib/releases/releases.db RELEASES_CONFIG=/etc/releases/config.json
EXPOSE 8082
ENTRYPOINT ["/usr/local/bin/releases", "serve"]
