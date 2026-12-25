# Third-party notices

Third-party components retain their original licenses.

## Source and packages

- Node's automatic startup bundles OpenTelemetry batch processors and metric collection
  with a local timer binding. Keep the [startup notices](sdks/node/THIRD_PARTY_NOTICES.txt)
  and license banners in both formats.
- The Node SDK bundles OpenTelemetry trace, log and metric serializers, the
  metric exporter base and the private trace provider. Retain the
  copyright banners and [OpenTelemetry and build runtime notices](sdks/node/THIRD_PARTY_NOTICES.txt).
- The [native Python extension](sdks/native/native/THIRD_PARTY_NOTICES.txt) and
  [Ruby extension](sdks/native/ruby/THIRD_PARTY_NOTICES.txt) carry notices for
  their Rust dependencies. The pure Python wheels contain no native extension.
  For musllinux wheels bundling Alpine libgcc_s, also see the
  [runtime notices](sdks/native/native/wheel-notices/NOTICE) and
  [source and build instructions](sdks/native/native/wheel-notices/SOURCE).
- See the [image inventory](image/THIRD_PARTY_NOTICES.md) for the server,
  supervisor, supporting programs and libraries. The build installs notices
  in `/usr/share/struct/licenses/`.

## Checking a change

Use Python 3.11 or newer and the pinned Rust toolchain on Linux.
Fetch both locked dependency sets once. The checks then run offline.

```sh
cargo fetch --locked
cargo fetch --locked --manifest-path sdks/native/native/Cargo.toml
python3 scripts/check_licenses.py
```

Run `python3 -B scripts/test_licenses.py -v` with npm and uv installed to check
the npm package contents and both pure Python wheels.

After changing dependencies, review their licenses, bundled code and notices.
Refresh the image inventory with `image/rust-crates.sh > image/licenses/rust-crates.tsv`
and regenerate notices with `python3 scripts/check_licenses.py --write`.
Check the diff and inspect the final archives for additional linked or bundled
software, including toolchain and platform libraries.
