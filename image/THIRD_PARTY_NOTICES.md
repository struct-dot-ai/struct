# Third-party software in the Struct image

Struct's own code is under the MIT License (see `LICENSE`). See
`rust-crates-licences.txt` for Rust dependency licenses and `rust-supplement.txt` for notices
from within crates and the rust-rdkafka bindings license.

The Struct image bundles the software below beside Struct's own two programs,
`struct-server` and `struct-supervisor`. Each piece keeps its own licence. In the image, this file
and the licence texts it names are in `/usr/share/struct/licenses/`, and each Debian package's
copyright file is in `/usr/share/doc/<package>/copyright`.

| Software | Version | Licence | In the image | Licence text in `/usr/share/struct/licenses/` |
|---|---|---|---|---|
| [ClickHouse](https://github.com/ClickHouse/ClickHouse) | 26.6.8.7 | Apache-2.0 | `/usr/bin/clickhouse` | `clickhouse.LICENSE`; the libraries built into the binary and their license texts are in `clickhouse-libraries.tsv`, which the build reads from the binary's `system.licenses` table |
| [OpenTelemetry Collector Contrib](https://github.com/open-telemetry/opentelemetry-collector-contrib) (`otelcol-contrib`) | 0.165.0 | Apache-2.0 | `/usr/local/bin/otelcol-contrib` | `opentelemetry-collector-contrib.LICENSE` and its `NOTICE`, `opentelemetry-collector-contrib.NOTICE`. See `collector-go.txt` for module licenses and notices. The Go modules keep their own licences (Apache-2.0, BSD, MIT, MPL-2.0 and others); `go version -m` on the binary lists them |
| [PostgreSQL](https://www.postgresql.org/), the PGDG build for Debian 12 | 16.15 | PostgreSQL Licence | `/usr/lib/postgresql/16`, `/usr/share/postgresql/16`, `/usr/local/lib/libpq.so.5*` | `postgresql-16.copyright`, the server package copyright file. See also `postgresql-client-16.copyright`, `libpq5.copyright` and `postgres-packages.tsv` for exact component versions |
| Debian 12 (bookworm) and its packages | As installed; `dpkg -l` in the image lists them | Each package's own: mostly GPL-2.0+, LGPL-2.1+, BSD and MIT | `/` | `/usr/share/doc/<package>/copyright`. Among them: curl (curl licence), the DejaVu fonts (Bitstream Vera Fonts licence, with DejaVu's changes in the public domain), ICU (Unicode-3.0), libxml2 (MIT), OpenSSL 3 (Apache-2.0), OpenLDAP (OLDAP-2.8), MIT Kerberos (MIT), GNU Readline (GPL-3.0+), tzdata (public domain) and ca-certificates (MPL-2.0) |
| Rust crates in `struct-server` and `struct-supervisor`, about 250 | As in `Cargo.lock`; `rust-crates.tsv` lists each | Each crate's own, listed in `rust-crates.tsv`: mostly MIT, Apache-2.0 or either, and also BSD-3-Clause, ISC, Unicode-3.0, Zlib, CDLA-Permissive-2.0 and others | `/usr/local/bin/struct-*` | `rust-crates-licences.txt`: licence files collected by the build, with additional notices in `rust-supplement.txt` |
| npm packages bundled into the web app (`web/app`): React, React Router, Radix UI, TanStack Query, Recharts, Vega, Lucide, the Inter and Geist Mono fonts and others | As in `web/pnpm-lock.yaml` | Each package's own: mostly MIT, and also ISC, BSD-3-Clause, Apache-2.0 and SIL Open Font License 1.1 (the fonts) | `/usr/share/struct/web` | `web-packages.txt`: each bundled package's name, version and licence, with the licence and notice files it publishes, collected by the build |
| C libraries those crates build from source: for Kafka, [librdkafka](https://github.com/confluentinc/librdkafka) (`rdkafka-sys`), [OpenSSL](https://www.openssl.org/) (`openssl-src`) and [zstd](https://github.com/facebook/zstd) (`zstd-sys`); and [mimalloc](https://github.com/microsoft/mimalloc) (`libmimalloc-sys`), `struct-server`'s memory allocator. `libz-sys` builds none: it links Debian's zlib (`zlib1g`), a Debian package above | librdkafka 2.12.1, OpenSSL 3.6.3 and zstd 1.5.7, as those crates' versions name; mimalloc 3.3.2, as bundled in `libmimalloc-sys` 0.1.49 | librdkafka BSD-2-Clause (with the licences of the code it bundles), OpenSSL Apache-2.0, zstd BSD-3-Clause, mimalloc MIT | Compiled into `/usr/local/bin/struct-server` | At the end of `rust-crates-licences.txt` |

The collector supplement groups identical texts by their source paths. It includes both
Linux architectures, Go 1.27.3 and the OBI v0.15.2 sources used by the
[upstream build](https://github.com/open-telemetry/opentelemetry-collector-releases/blob/b9425f263115f328bc3bd4e65b825101b499f144/distributions/otelcol-contrib/manifest.yaml).
The SpdyStream `spdy/PATENTS` grant is reproduced under `go/PATENTS` in `collector-go.txt`.
Individual builds may use only part of a module. The collector entry point uses the
collector license. Source archives for the Go modules, including MPL-covered files,
are available at `https://proxy.golang.org/<module>/@v/<version>.zip` using the module
and version before each file path. Encode uppercase letters as `!` followed by the
lowercase letter. For example, download the [MySQL driver source](https://proxy.golang.org/github.com/go-sql-driver/mysql/@v/v1.10.1.zip).
The collector binary is copied unchanged. `collector-sources.tsv` lists the exact
source archives and SHA-256 hashes for the MPL modules, the profiler and OpenTelemetry
eBPF Instrumentation (OBI), including its generated objects. The profiler distribution
includes kernel programs under GPL-2.0-only. The OBI distribution includes kernel
programs with their own notices. See the license and warranty disclaimers in
`collector-go.txt` and the individual source files for the terms of each component.

For ClickHouse, see the [release sources](https://github.com/ClickHouse/ClickHouse/tree/7d517d94ef268330a7ee49460332764f92f38d5b)
and the [pinned Rust dependencies](https://github.com/ClickHouse/rust_vendor/tree/e7b13e76a6f7f9b6408d0695663539a89b010c4c).
The upstream inventory includes build tools and packages for other platforms.
`clickhouse-rust-supplement.txt` supplies the named grants for polyglot-sql, skim,
skim-common and skim-tuikit where the inventory contains template text.

The ClickHouse inventory contains relative license paths for plotters, plotters-backend and
plotters-svg 0.3.7. Their shared [MIT grant](https://github.com/plotters-rs/plotters/blob/v0.3.7/LICENSE)
is in `clickhouse-plotters.LICENSE`. For the dual MIT or Apache-2.0 entries that name only the
license options (half, symbolic_expressions, typenum, zstd-safe and zstd-sys), see the Apache-2.0
terms in `clickhouse.LICENSE`.

### Libraries in the ClickHouse executable

The following libraries are included in ClickHouse builds. See their entries
in `clickhouse-libraries.tsv` for the GNU LGPL 2.1 text. The links identify
the exact source revisions. See individual source files for their applicable notices.

- [Lemmagen](https://github.com/ClickHouse/lemmagen-c/tree/59537bdcf57bbed17913292cb4502d15657231f1)
- [GNU SASL](https://github.com/ClickHouse/libgsasl/tree/2d16b4e0d9435bec4546875ef07d36383bb993a5)
- [libssh](https://github.com/ClickHouse/libssh/tree/c0083428b0c7f97f7b6a9c212d630c49b72a2d7a)
- [MariaDB Connector/C](https://github.com/ClickHouse/mariadb-connector-c/tree/95d6264bb43d31f825cf2f85ce1928557457b62d)
- [libnuma](https://github.com/ClickHouse/numactl/tree/ff32c618d63ca7ac48cce366c5a04bb3563683a0)

[MariaDB Connector/C acknowledgment](https://github.com/ClickHouse/mariadb-connector-c/blob/95d6264bb43d31f825cf2f85ce1928557457b62d/README#L7-L8)

> This product includes PHP software, freely available from
> <http://www.php.net/software/>

### PostgreSQL and Debian

Struct copies the PostgreSQL programs, sample configuration and libpq from the pinned
PostgreSQL image. It omits JIT files and sets the sample to listen only on a local socket.
See the [PostgreSQL package archive](https://apt-archive.postgresql.org/pub/repos/apt/pool/main/p/)
for the source packages identified in `postgres-packages.tsv`.

`debian-base.tsv` and `debian-runtime.tsv` list installed binary and source package versions
before and after the Debian package installation. Look up each source by its source
name and source version in [Debian Snapshot](https://snapshot.debian.org/package/).

The ClickHouse and OpenTelemetry Collector Contrib license and notice files in
`licenses/` come from their respective `v26.6.8.7-stable` and `v0.165.0` tags.

After a dependency change, run `image/rust-crates.sh > image/licenses/rust-crates.tsv`
from the project root and regenerate the supplement with
`python3 scripts/check_licenses.py --write`. The image build runs
`image/rust-crates.sh --texts` to produce `rust-crates-licences.txt`.


## Refresh the collector supplement

Run `python3 image/collector-notices.py INPUTS > collector-go.new` from the repository
root. Use Python 3.11 or newer. Put these release artifacts in `INPUTS` with their
original names.

- The amd64 and arm64 Linux `.tar.gz.sbom.json` files from the
  [collector release](https://github.com/open-telemetry/opentelemetry-collector-releases/releases/tag/v0.165.0).
- The [generated OBI sources](https://github.com/open-telemetry/opentelemetry-ebpf-instrumentation/releases/download/v0.15.2/obi-v0.15.2-source-generated.tar.gz)
  and [Go sources](https://go.dev/dl/go1.27.3.src.tar.gz).
- Each checksummed module ZIP in the Go proxy layout above, relative to `INPUTS`.
  A populated Go module cache uses the same layout under `cache/download`.

Compare the binary hashes with the release inventories on both platforms. Review
file-level terms, embedded objects and source availability separately. After reviewing
the generated diff, replace `image/licenses/collector-go.txt` and refresh the checked
digest in `scripts/check_licenses.py`. The regular build uses the checked-in file.
