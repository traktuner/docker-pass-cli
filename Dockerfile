# syntax=docker/dockerfile:1.29

ARG RUST_BUILD_IMAGE=rust:1.101.0-trixie
ARG PROTON_PASS_VERSION=2.8.2
ARG PROTON_PASS_COMMIT=45a4ae3b74195a9a478b9124ec1a39214a5bd898

FROM ${RUST_BUILD_IMAGE} AS broker-builder
ARG TARGETPLATFORM
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY broker/Cargo.toml broker/Cargo.toml
RUN mkdir -p broker/src && \
    printf 'fn main() {}\n' > broker/src/main.rs
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=broker-target-${TARGETPLATFORM},target=/src/target,sharing=locked \
    cargo build --locked --release --package proton-pass-broker
COPY broker/src broker/src
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=broker-target-${TARGETPLATFORM},target=/src/target,sharing=locked \
    touch broker/src/main.rs && \
    cargo build --locked --release --package proton-pass-broker && \
    install -D -m 0755 target/release/proton-pass-broker \
      /out/proton-pass-broker

FROM ${RUST_BUILD_IMAGE} AS pass-cli-builder
ARG PROTON_PASS_COMMIT
ARG TARGETPLATFORM
RUN apt-get update && \
    apt-get install --yes --no-install-recommends git ca-certificates && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /src
RUN git init . && \
    git remote add origin https://github.com/protonpass/pass-cli.git && \
    git fetch --depth 1 origin "${PROTON_PASS_COMMIT}" && \
    git checkout --detach "${PROTON_PASS_COMMIT}" && \
    test "$(git rev-parse HEAD)" = "${PROTON_PASS_COMMIT}"
COPY upstream-lock-patches /upstream-lock-patches
COPY scripts/apply-upstream-lock-patch.sh /apply-upstream-lock-patch.sh
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    /bin/sh /apply-upstream-lock-patch.sh "${PROTON_PASS_COMMIT}"
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=pass-cli-target-${TARGETPLATFORM},target=/src/target,sharing=locked \
    cargo build --locked --release --package pass-cli && \
    install -D -m 0755 target/release/pass-cli /out/pass-cli

FROM cgr.dev/chainguard/glibc-dynamic:latest@sha256:3371bb1e032be3728ed6c2d511e1304224e1ab491698b9fb931300801fa84e72
ARG PROTON_PASS_VERSION
ARG PROTON_PASS_COMMIT

LABEL org.opencontainers.image.title="Proton Pass Broker" \
      org.opencontainers.image.description="Scoped Unix-socket broker for Proton Pass CLI" \
      org.opencontainers.image.source="https://github.com/traktuner/docker-pass-cli" \
      org.opencontainers.image.licenses="GPL-3.0-only" \
      org.opencontainers.image.version="${PROTON_PASS_VERSION}" \
      org.opencontainers.image.revision="${PROTON_PASS_COMMIT}" \
      io.traktuner.proton-pass.version="${PROTON_PASS_VERSION}" \
      io.traktuner.proton-pass.commit="${PROTON_PASS_COMMIT}"

COPY --from=broker-builder /out/proton-pass-broker /usr/local/bin/proton-pass-broker
COPY --from=pass-cli-builder /out/pass-cli /usr/local/bin/pass-cli
COPY LICENSE THIRD_PARTY_NOTICES.md /licenses/

USER 1001:0
ENTRYPOINT ["/usr/local/bin/proton-pass-broker"]
CMD ["serve"]
