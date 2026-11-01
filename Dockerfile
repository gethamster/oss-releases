FROM rust:1.98-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock LICENSE ./
COPY src ./src
RUN --mount=type=cache,id=release-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=release-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=release-cargo-target,target=/src/target,sharing=locked \
    cargo build --release --locked --bin releases && mkdir -p /out && cp target/release/releases /out/releases

FROM debian:bookworm-slim AS cloud
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git curl gnupg && \
    echo "deb [signed-by=/usr/share/keyrings/cloud.google.gpg] https://packages.cloud.google.com/apt cloud-sdk main" > /etc/apt/sources.list.d/google-cloud-sdk.list && \
    curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg | gpg --dearmor -o /usr/share/keyrings/cloud.google.gpg && \
    apt-get update && apt-get install -y --no-install-recommends google-cloud-cli && \
    rm -rf /var/lib/apt/lists/*
COPY --from=build /out/releases /usr/local/bin/releases
COPY --from=build /src/LICENSE /usr/local/share/licenses/releases/LICENSE
RUN groupadd --gid 10001 releases && useradd --uid 10001 --gid 10001 --no-create-home releases && \
    mkdir -p /var/lib/releases && chown 10001:10001 /var/lib/releases
USER 10001:10001
ENV RELEASES_BIND=0.0.0.0:8082 RELEASES_DB=/var/lib/releases/releases.db RELEASES_CONFIG=/etc/releases/config.json
EXPOSE 8082
ENTRYPOINT ["/usr/local/bin/releases", "serve"]

# Local promotion needs only the verified executable, Git and Docker/Compose.
FROM debian:bookworm-slim AS local
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git && rm -rf /var/lib/apt/lists/*
COPY --from=docker:27.5.1-cli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=docker:27.5.1-cli /usr/local/libexec/docker/cli-plugins/docker-compose /usr/local/libexec/docker/cli-plugins/docker-compose
COPY --from=build /out/releases /usr/local/bin/releases
COPY --from=build /src/LICENSE /usr/local/share/licenses/releases/LICENSE
RUN groupadd --gid 10001 releases && useradd --uid 10001 --gid 10001 --no-create-home releases && \
    mkdir -p /var/lib/releases && chown 10001:10001 /var/lib/releases
ARG SOURCE_COMMIT
ARG SOURCE_TREE
LABEL org.opencontainers.image.revision=$SOURCE_COMMIT sh.horde.tree=$SOURCE_TREE
USER 10001:10001
ENV RELEASES_BIND=0.0.0.0:8082 RELEASES_DB=/var/lib/releases/releases.db RELEASES_CONFIG=/etc/releases/config.json
EXPOSE 8082
ENTRYPOINT ["/usr/local/bin/releases", "serve"]

FROM cloud AS default
