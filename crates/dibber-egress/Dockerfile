# The egress sidecar: an allowlist HTTP/CONNECT proxy.
# Dibber builds this locally on first use (`docker build`, tagged with a hash
# of this file and the crate source); nothing is published anywhere.
#
# Pinned bases, read from the Docker Hub tag listings (hub.docker.com/_/rust, /_/alpine) on 2026-12-08:
#   rust:1.100.1-alpine3.24  (official Rust image; edition 2024 needs >= 1.85)
#   alpine:3.24             (the runtime stage: a shell and nothing else we need)
# Re-check the tags before bumping; don't pick versions from memory.
FROM rust:1.100.1-alpine3.24 AS build
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM alpine:3.24
COPY --from=build /src/target/release/dibber-egress /usr/local/bin/dibber-egress
USER nobody
EXPOSE 3128
ENTRYPOINT ["/usr/local/bin/dibber-egress"]
