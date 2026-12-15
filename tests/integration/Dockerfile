# syntax=docker/dockerfile:1
FROM rust:1.100.0-slim-trixie@sha256:e9d95b74296f7126a83ae3d041aeaba1ff4c478f13abc5cc034fcf7c131c3d4a AS rust
FROM golang:1.27.4-trixie@sha256:b54b2639de8c1bfe538ec5ffc45f29b1932235ac5f6d63c059853646677112d9 AS go
FROM node:26.13.1-trixie-slim@sha256:e6bedef217677b276c591795e169840edd9096dbf13f29df8ef8d1856b8820bc AS node
FROM python:3.15.2-slim-trixie@sha256:65a65fc7b30b06cb6df4930fd4650697cb23f4c2698ab81fc87e4b031bc36928 AS python

FROM rust AS rust-tools
RUN --mount=type=bind,source=tools/repo/linux-rust-packages.txt,target=/tmp/linux-rust-packages.txt \
    apt-get update && \
    xargs -r apt-get install -y --no-install-recommends build-essential ca-certificates curl git libssl-dev < /tmp/linux-rust-packages.txt && \
    rm -rf /var/lib/apt/lists/*
RUN --mount=type=bind,source=tools/repo/protoc-linux.sh,target=/tmp/protoc-linux.sh \
    bash /tmp/protoc-linux.sh /usr/local

FROM rust-tools AS vectors-builder
RUN apt-get update && apt-get install -y --no-install-recommends rsync && \
    rm -rf /var/lib/apt/lists/* && mkdir -m 1777 /cache /mirror
ENV HOME=/cache PATH=/usr/local/go/bin:$PATH CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4 GOPATH=/cache/go GOCACHE=/cache/go-build
WORKDIR /workspace

FROM vectors-builder AS services-builder
COPY --from=go /usr/local/go /usr/local/go
RUN apt-get update && apt-get install -y --no-install-recommends python3 libcjson-dev && rm -rf /var/lib/apt/lists/*

# Only the locked dependencies are part of the stable platform. The local
# workspace package resolves back into the current read-only test view.
FROM node AS node-dependencies
RUN npm install --global pnpm@12.21.0
WORKDIR /opt/whalerein-node
COPY --chmod=0644 package.json pnpm-workspace.yaml pnpm-lock.yaml ./
RUN --mount=type=cache,id=whalerein-integration-pnpm,target=/cache/pnpm,sharing=locked \
    pnpm install --prod --frozen-lockfile --store-dir /cache/pnpm

# Test-only DSH tools are pinned independently of application packages.
FROM node AS native-tools
WORKDIR /opt/native
COPY --chmod=0644 tests/integration/native/package.json tests/integration/native/package-lock.json ./
RUN --mount=type=cache,id=whalerein-native-npm,target=/root/.npm,sharing=locked \
    npm ci --ignore-scripts --no-audit --no-fund

# Pre-populate Go module cache so offline vector/service test containers can run `go test`.
FROM go AS go-dependencies
WORKDIR /src
COPY --chmod=0644 go.mod go.sum ./
RUN --mount=type=cache,id=whalerein-integration-gomod,target=/cache/gomod,sharing=locked \
    GOMODCACHE=/cache/gomod go mod download && \
    mkdir -p /opt/whalerein-go/pkg && \
    cp -a /cache/gomod /opt/whalerein-go/pkg/mod

FROM python AS vectors
COPY --from=go /usr/local/go /usr/local/go
COPY --from=go-dependencies /opt/whalerein-go /opt/whalerein-go
COPY --from=rust-tools /usr/local/bin/protoc /usr/local/bin/protoc
COPY --from=rust-tools /usr/local/include/google /usr/local/include/google
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node-dependencies /opt/whalerein-node /opt/whalerein-node
RUN apt-get update && apt-get install -y --no-install-recommends libatomic1 && rm -rf /var/lib/apt/lists/*
RUN python3 -m pip install --no-cache-dir pytest==9.2.0
ENV PATH=/usr/local/go/bin:$PATH PYTHONPATH=/workspace/tools/repo/src WHALEREIN_INTEGRATION_CONTAINER=1 PYTHONDONTWRITEBYTECODE=1 \
    GOMODCACHE=/opt/whalerein-go/pkg/mod GOCACHE=/tmp/go-build
WORKDIR /workspace

FROM vectors AS services
USER root
ENV DEBIAN_FRONTEND=noninteractive PATH=/usr/local/go/bin:/usr/local/bin:$PATH \
    LD_LIBRARY_PATH=/usr/local/lib WHALEREIN_INTEGRATION_CONTAINER=1 \
    PYTHONPATH=/workspace/tools/repo/src PYTHONDONTWRITEBYTECODE=1 \
    GOMODCACHE=/opt/whalerein-go/pkg/mod GOCACHE=/tmp/go-build
RUN apt-get update && apt-get install -y --no-install-recommends \
    openssl libcjson1 libssl3t64 libnuma1 liburing2 libdbus-1-3 libatomic1 \
    dbus-daemon dbus-bin gnome-keyring libsecret-tools iproute2 && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
ENTRYPOINT []

FROM services AS native
COPY --from=native-tools /opt/native /opt/native
ENV PATH=/opt/native/node_modules/.bin:$PATH
