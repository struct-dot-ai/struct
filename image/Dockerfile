# syntax=docker/dockerfile:1
#
# The Struct image: the Struct binary, the stock OpenTelemetry collector, PostgreSQL and
# ClickHouse in one container, started and watched by struct-supervisor. README.md says how to
# run it and what each setting does.
#
# Build with the repository root as the context. Dockerfile.dockerignore selects the Rust
# crates, contracts and image inputs:
#
#   docker buildx build -f image/Dockerfile -t struct:dev .
#   docker buildx build -f image/Dockerfile --platform linux/amd64,linux/arm64 .
#   docker buildx build -f image/Dockerfile --build-arg BUILD_JOBS=2 .   # a shared machine
#
# By default the image compiles struct-server and struct-supervisor from source. A build that
# compiled them already, in the builder image named below (CI does, with a cache of its own), hands
# them in instead, with the crates' licence texts (rust-crates.sh --texts), from a directory
# holding the three:
#
#   docker buildx build -f image/Dockerfile --build-arg STRUCT_BINARIES=prebuilt \
#       --build-context struct-prebuilt=<directory> .
#
# Every base is pinned by digest (a multi-platform index, so each platform gets its own build):
#
#   Rust 1.99.1, the pin in rust-toolchain.toml
#   Debian 12 (bookworm), the runtime
#   PostgreSQL 16.15, from the postgres image (PGDG's Debian 12 build)
#   ClickHouse 26.6.8.7
#   OpenTelemetry Collector Contrib 0.165.0
#   Node.js 24.22.3, which builds the web app only: the image does not hold it
#
# Changing a version means changing its tag and digest together:
#   docker buildx imagetools inspect <image>:<tag>

ARG RUST_IMAGE=rust:1.99.1-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c
ARG DEBIAN_IMAGE=debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
ARG POSTGRES_IMAGE=postgres:16.15-bookworm@sha256:5264710be20f409750ac6dc4e5706dcef929c87e241605463f0f9aefa932a8d9
ARG CLICKHOUSE_IMAGE=clickhouse/clickhouse-server:26.6.8.7@sha256:2c870d77ea76e955fb1c8dad536ad40a1236b6093db0c4966e22d21d4428982b
ARG COLLECTOR_IMAGE=otel/opentelemetry-collector-contrib:0.165.0@sha256:e40d61f10c9a617cca1ffd1be4d7e2b3a4b0f0001798ff07e58cabe82e618cea
ARG NODE_IMAGE=node:24.22.3-bookworm-slim@sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530
# Where the Struct binary and the supervisor come from: source (compiled here) or prebuilt.
ARG STRUCT_BINARIES=source

# PostgreSQL's server and client programs, its shared files and libpq, without the JIT compiler
# (llvmjit and its bitcode need LLVM, about 130 MB; the supervisor runs PostgreSQL with jit=off).
# The postgres image keeps postgresql.conf.sample one directory up, with listen_addresses set to
# '*', and links to it: the copy here is the file itself, listening on no TCP address, as the
# supervisor runs PostgreSQL. Nothing copied may be a link to something left behind.
FROM ${POSTGRES_IMAGE} AS postgres
RUN set -eux; \
    mkdir -p /out/usr/lib/postgresql /out/usr/share/postgresql /out/usr/local/lib \
        /out/usr/share/struct/licenses; \
    cp -a /usr/lib/postgresql/16 /out/usr/lib/postgresql/; \
    rm -rf /out/usr/lib/postgresql/16/lib/llvmjit* /out/usr/lib/postgresql/16/lib/bitcode; \
    cp -a /usr/share/postgresql/16 /out/usr/share/postgresql/; \
    sample=/out/usr/share/postgresql/16/postgresql.conf.sample; \
    rm -f "$sample"; \
    sed "s/^listen_addresses = '\*'\$/listen_addresses = ''/" \
        /usr/share/postgresql/16/postgresql.conf.sample > "$sample"; \
    grep -q "^listen_addresses = ''\$" "$sample"; \
    cp -a /usr/lib/"$(uname -m)"-linux-gnu/libpq.so.5* /out/usr/local/lib/; \
    for pkg in postgresql-16 postgresql-client-16 libpq5; do \
        cp -L "/usr/share/doc/$pkg/copyright" "/out/usr/share/struct/licenses/$pkg.copyright"; \
    done; \
    dpkg-query -W -f='${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' postgresql-16 postgresql-client-16 libpq5 \
        > /out/usr/share/struct/licenses/postgres-packages.tsv; \
    test -z "$(find /out -xtype l)"

FROM ${CLICKHOUSE_IMAGE} AS clickhouse

# The libraries built into the ClickHouse binary and their licences, from the binary itself.
# The list is the same on every platform, so it is made once, on the machine that builds.
FROM --platform=$BUILDPLATFORM ${CLICKHOUSE_IMAGE} AS clickhouse-licences
RUN clickhouse local --query "SELECT library_name, license_type, license_path, license_text \
        FROM system.licenses ORDER BY library_name FORMAT TSVWithNames" \
    > /clickhouse-libraries.tsv

FROM ${COLLECTOR_IMAGE} AS collector

# The Struct binary and the supervisor, in one cargo build (Debian 12, as the runtime:
# a binary built against a newer glibc does not start there). Cargo's downloads and build output
# stay in cache mounts between builds on one machine, and the binaries leave without symbol
# tables. The licence texts of the crates compiled in come from the same copies of their sources.
#
# Cargo judges Struct's own crates by their files' times, and the cache may hold a build of another
# copy of them (another checkout built on this machine, or an older edit) with newer times. So every
# file copied in is first made newer than anything in the cache: Struct's own crates are always
# compiled from this build's files, and only the crates.io dependencies are taken from the cache.
FROM ${RUST_IMAGE} AS binaries-source
# How many jobs cargo runs at once; empty (the default) uses every core. Never name a build
# argument CARGO_*: cargo reads those, and an empty one is refused.
ARG BUILD_JOBS=
ARG TARGETARCH
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
WORKDIR /src/struct
COPY . /src/struct/
RUN --mount=type=cache,id=struct-image-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=struct-image-target-${TARGETARCH},target=/src/struct/target,sharing=locked \
    set -eux; \
    find /src -path /src/struct/target -prune -o -type f -exec touch {} +; \
    cargo build --release --locked ${BUILD_JOBS:+-j $BUILD_JOBS} \
        --bin struct-server --bin struct-supervisor; \
    mkdir -p /out; \
    cp target/release/struct-server target/release/struct-supervisor /out/; \
    cargo fetch --locked --target x86_64-unknown-linux-gnu --target aarch64-unknown-linux-gnu; \
    image/rust-crates.sh --texts > /out/rust-crates-licences.txt

# Export only the three inputs needed for a release. Compile each on its native runner.
FROM scratch AS export-binaries
COPY --from=binaries-source /out/ /

# The same two binaries and the licence texts, made before this build in the builder image above
# (the runtime's checks below run the binaries, so ones built elsewhere fail here).
FROM scratch AS binaries-prebuilt
COPY --from=struct-prebuilt struct-server struct-supervisor rust-crates-licences.txt /out/

# A release provides a directory per architecture in one build context.
FROM scratch AS binaries-native
ARG TARGETARCH
COPY --from=struct-prebuilt --chmod=0755 /${TARGETARCH}/struct-server /${TARGETARCH}/struct-supervisor /out/
COPY --from=struct-prebuilt /${TARGETARCH}/rust-crates-licences.txt /out/

FROM binaries-${STRUCT_BINARIES} AS binaries

# The two programs the image's acceptance test (tests/smoke.sh) runs beside the image, from the
# crates' examples: the end-to-end proof's batch encoder and its webhook receiver, built as the
# binaries are, with the same cache and the same care. Not part of the image; CI builds them in its
# own compile step:
#
#   docker buildx build -f image/Dockerfile --target acceptance-tools \
#       --output type=local,dest=<directory> .
FROM ${RUST_IMAGE} AS acceptance-tools-build
ARG BUILD_JOBS=
ARG TARGETARCH
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
WORKDIR /src/struct
COPY . /src/struct/
RUN --mount=type=cache,id=struct-image-cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=struct-image-target-${TARGETARCH},target=/src/struct/target,sharing=locked \
    set -eux; \
    find /src -path /src/struct/target -prune -o -type f -exec touch {} +; \
    cargo build --release --locked ${BUILD_JOBS:+-j $BUILD_JOBS} \
        -p struct-server --example observation_batch -p struct-evaluator --example receiver; \
    mkdir -p /out; \
    cp target/release/examples/observation_batch target/release/examples/receiver /out/

FROM scratch AS acceptance-tools
COPY --from=acceptance-tools-build /out/ /

# The web app (web/app), built once on the machine that builds: its output is the same on every
# platform. pnpm is the version web/package.json names, installed by corepack, and the install
# takes exactly the lockfile's packages. Only the build and the licences of the packages it bundles
# leave this stage.
FROM --platform=$BUILDPLATFORM ${NODE_IMAGE} AS web
WORKDIR /src/struct/web
COPY web/package.json web/pnpm-lock.yaml web/pnpm-workspace.yaml /src/struct/web/
COPY web/patches/ /src/struct/web/patches/
COPY web/ui/package.json /src/struct/web/ui/
COPY web/app/package.json /src/struct/web/app/
RUN --mount=type=cache,id=struct-image-pnpm-store,target=/pnpm-store,sharing=locked \
    set -eux; \
    corepack enable; \
    pnpm config set store-dir /pnpm-store; \
    pnpm install --frozen-lockfile --ignore-scripts
COPY web/ /src/struct/web/
COPY image/web-licences.mjs /src/struct/
RUN --mount=type=cache,id=struct-image-pnpm-store,target=/pnpm-store,sharing=locked \
    set -eux; \
    pnpm --filter struct-web-app run build; \
    mkdir -p /out/usr/share/struct/licenses; \
    cp -a app/dist /out/usr/share/struct/web; \
    test -f /out/usr/share/struct/web/index.html; \
    pnpm --filter struct-web-app licenses list --prod --json > /tmp/web-packages.json; \
    node /src/struct/web-licences.mjs /tmp/web-packages.json > /out/usr/share/struct/licenses/web-packages.txt

FROM ${DEBIAN_IMAGE} AS runtime
# The libraries PostgreSQL's programs link (from Debian 12, the postgres image's own release),
# tzdata (PostgreSQL reads the system's time zones), curl (the supervisor's checks of ClickHouse,
# which may be external and on TLS), the CA certificates for an external store over TLS and the
# DejaVu fonts (the alert card's chart is drawn in DejaVu Sans Mono, STRUCT_SLACK_CHART_FONT).
RUN set -eux; \
    mkdir -p /usr/share/struct/licenses; \
    dpkg-query -W -f='${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' > /usr/share/struct/licenses/debian-base.tsv; \
    apt-get -o APT::Update::Error-Mode=any update; \
    DEBIAN_FRONTEND=noninteractive apt-get upgrade -y; \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl fonts-dejavu-core tzdata \
        libgssapi-krb5-2 libicu72 libldap-2.5-0 libreadline8 libssl3 libxml2 libxslt1.1; \
    dpkg-query -W -f='${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' > /usr/share/struct/licenses/debian-runtime.tsv; \
    rm -rf /var/lib/apt/lists/*

COPY --from=postgres /out/ /
COPY --from=clickhouse /usr/bin/clickhouse /usr/bin/clickhouse
COPY --from=collector /otelcol-contrib /usr/local/bin/otelcol-contrib
COPY --from=binaries /out/struct-server /out/struct-supervisor /usr/local/bin/
COPY --from=binaries /out/rust-crates-licences.txt /usr/share/struct/licenses/
COPY --from=web /out/ /

# The collector's configuration is the telemetry crate's, which writes into its tables, with the
# image's overlay over it (loopback only, an absolute memory limit), and the telemetry crate's
# Kafka pipelines, which the supervisor adds when STRUCT_KAFKA_BROKERS is set.
COPY crates/struct-telemetry/collector/config.yaml /etc/struct/collector/config.yaml
COPY image/collector-overlay.yaml /etc/struct/collector/image.yaml
COPY crates/struct-telemetry/collector/kafka.yaml /etc/struct/collector/kafka.yaml
COPY image/clickhouse/ /etc/struct/clickhouse/
COPY image/THIRD_PARTY_NOTICES.md image/licenses/ /usr/share/struct/licenses/
COPY --from=clickhouse-licences /clickhouse-libraries.tsv /usr/share/struct/licenses/clickhouse-libraries.tsv

# One user for every process, uid and gid 10001. /var/lib/struct holds everything that must
# survive a restart; /run/struct this run's sockets and lock files. Then every program must start
# and find its libraries.
RUN set -eux; \
    ldconfig; \
    groupadd --system --gid 10001 struct; \
    useradd --system --uid 10001 --gid struct --home-dir /home/struct --create-home \
        --shell /usr/sbin/nologin struct; \
    install -d -o struct -g struct -m 0750 /var/lib/struct; \
    install -d -o struct -g struct -m 0755 /run/struct; \
    if ldd /usr/lib/postgresql/16/bin/* /usr/lib/postgresql/16/lib/*.so \
        /usr/local/bin/struct-* 2>/dev/null | grep 'not found'; then exit 1; fi; \
    /usr/lib/postgresql/16/bin/postgres --version; \
    /usr/lib/postgresql/16/bin/psql --version; \
    clickhouse --version; \
    otelcol-contrib --version; \
    struct-server --version; \
    struct-supervisor --version; \
    test -f /usr/share/struct/web/index.html; \
    curl --version | head -1

ENV PATH=/usr/lib/postgresql/16/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    STRUCT_WEB_DIR=/usr/share/struct/web \
    HOME=/home/struct \
    LANG=C.UTF-8 \
    TZ=UTC
LABEL org.opencontainers.image.title="Struct" \
      org.opencontainers.image.description="Struct in one container: the Struct binary, the OpenTelemetry collector, PostgreSQL and ClickHouse"
USER 10001:10001
WORKDIR /home/struct
# The Struct binary's port (STRUCT_PORT): the API, ingest and the web app. PostgreSQL, ClickHouse and the collector listen
# inside the container only.
EXPOSE 8080
VOLUME ["/var/lib/struct"]
ENTRYPOINT ["/usr/local/bin/struct-supervisor"]
