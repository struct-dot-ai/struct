# Struct

The open core of Struct: telemetry in, Observations, queries, monitors and alerts, for one
installation.

To run it, start with the [quick start](docs/self-hosting/quick-start.md). The [docs](docs/self-hosting/overview.md) cover
running it for real, keys, sending data, monitors and alerts, backups and upgrades, every setting,
and what this release does not do.

## Project status

Struct is under active development. The Rust server builds from this workspace.
The CLI and SDKs are moving here in stages. Use the guides for your installed version
while the migration is in progress.

| Path | Holds |
|---|---|
| `crates/` | The Rust crates, built together from `Cargo.toml` |
| [`cli/`](cli/README.md) | The command-line client for Struct Cloud and self-hosted Struct |
| [`image/`](image/README.md) | The container image |
| `web/` | The web app the server serves: `web/ui` holds the pages and `web/app` the app. Run `pnpm install`, then `pnpm run typecheck`, `lint`, `format:check`, `test` and `build` there |
| [`docs/self-hosting/`](docs/self-hosting/overview.md) | How to run it |
| [`scripts/`](scripts/store-tests.sh) | `store-tests.sh`: the crates' tests that need PostgreSQL or ClickHouse, against containers it starts and removes |

## License

Struct is licensed under the [MIT License](LICENSE).
