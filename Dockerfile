# syntax=docker/dockerfile:1

# x86_64 musl development image. Pinned to linux/amd64, so the
# x86_64-unknown-linux-musl target is a native build here (no cross toolchain
# on the host). Musl links statically, so the binary runs on any Linux distro.
#
# RUST_VERSION must stay in step with rust-toolchain.toml. RUSTUP_TOOLCHAIN
# pins it so rustup never tries to resolve the bind-mounted rust-toolchain.toml
# (which it cannot install into a read-only bind mount).

ARG RUST_VERSION=1.100.1

FROM --platform=linux/amd64 rust:${RUST_VERSION}-trixie

ARG RUST_VERSION

# libclang drives bindgen for cccc-rb's vendored Prism sources; git is used by
# the cache tests. musl-tools supplies musl-gcc for the grammar crates' C
# sources; rustfmt/clippy back the container lint tasks.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates git libclang-dev musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add rustfmt clippy \
    && rustup target add x86_64-unknown-linux-musl

ENV CARGO_TERM_COLOR=always \
    CARGO_TARGET_DIR=/build/target \
    RUSTUP_TOOLCHAIN=${RUST_VERSION}

# The checkout is bind-mounted here (compose.yaml), so a code change never
# invalidates this image.
WORKDIR /app
RUN mkdir -p /build/target /dist
