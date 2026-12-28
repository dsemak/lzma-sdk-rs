# `lzma-sdk-sys`

Low-level FFI crate and mirror workspace for the official `LZMA SDK`.

## Contents

- `src/`: Rust FFI surface for the selected SDK version
- `build.rs`: compiles the vendored C sources and generates Rust bindings from `LzmaLib.h`
- `lzma-sdk/<version>/`: normalized upstream SDK snapshots
- `manifest.toml`: recorded archive hashes and normalized tree hashes
- `releases.toml`: curated list of official archive URLs and dates
- `scripts/`: deterministic import and verification helpers, including `.7z` extraction via `py7zr`

## Imported versions

- `9.20`
- `16.04`
- `19.00`
- `23.01`
- `26.00`

For `9.20` and `16.04`, `build.rs` compiles a copy of `XzDec.c` with a fix for a double free in
`MixCoder_Free`. For `16.04` it also compiles a copy of `7zArcIn.c` with a fix for a null pointer
access when an archive has an empty name property. The snapshots themselves are not changed.

`SzArEx_Open` in `9.20` reads and writes out of bounds on damaged archives. Do not call it on
untrusted data.

## Update flow

```bash
python3 -m pip install -r lzma-sdk-sys/scripts/requirements.txt
python3 lzma-sdk-sys/scripts/import-lzma-sdk.py --all
python3 lzma-sdk-sys/scripts/verify-upstream.py --all --download-missing
cargo test
```

The canonical upstream pages are:

- [https://www.7-zip.org/sdk.html](https://www.7-zip.org/sdk.html)
- [https://www.7-zip.org/download.html](https://www.7-zip.org/download.html)

`lzma-sdk-sys/src/lib.rs` is only a thin include wrapper. The actual FFI items are generated automatically during build from the selected upstream `LzmaLib.h`.
