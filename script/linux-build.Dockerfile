# The Linux release build environment, for building on a machine that isn't
# Linux (script/release-local.sh runs it with Docker). Ubuntu 22.04 on purpose:
# a binary built against its glibc runs on older distros too (as in CI).
FROM ubuntu:22.04

ENV DEBIAN_FRONTEND=noninteractive
COPY linux-deps.sh /tmp/linux-deps.sh
RUN bash /tmp/linux-deps.sh \
 && apt-get install -y --no-install-recommends ca-certificates curl git file \
 && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable

# The smoke test commits in a temp repo.
RUN git config --global user.name "Dibber release" && git config --global user.email "release@localhost"
