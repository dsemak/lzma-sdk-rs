# `lzma-sdk-c-sys`

Low-level FFI crate and mirror workspace for the official `LZMA SDK`.

## Contents

- `src/`: Rust FFI surface for the selected SDK version
- `src/bindings/<version>/`: generated Rust bindings
- `bindgen/`: tool that generates the bindings
- `build.rs`: compiles the vendored C sources and picks the bindings for the target
- `c/`: C functions that `build.rs` adds to the SDK, and `PhysMem.c`, which is compiled on its own and
  returns the amount of RAM
- `lzma-sdk/<version>/`: normalized upstream SDK snapshots
- `manifest.toml`: recorded archive hashes and normalized tree hashes
- `releases.toml`: curated list of official archive URLs and dates
- `scripts/`: deterministic import and verification helpers, including `.7z` extraction via `py7zr`

The package on crates.io has only the files that a build needs: `src/`, `build.rs`,
`build_common.rs`, `c/`, and the `.c` and `.h` files from `lzma-sdk/<version>/C/`. The rest is in the
repository.

## Imported versions

- `9.20`
- `16.04`
- `19.00`
- `23.01`
- `26.00`

For `9.20` and `16.04`, `build.rs` compiles a copy of `XzDec.c` with a fix for a double free in
`MixCoder_Free`. The snapshots themselves are not changed.

For `16.04` and newer it compiles a copy of `7zArcIn.c` that refuses archives with a repeated file
property: names, attributes, creation or modification times, or the lists of empty streams, empty files
and anti items. The SDK leaked memory on some of them and could take minutes to open a small archive. For
`16.04` the copy also has a fix for a null pointer access when an archive has an empty name property.

For `19.00` and newer it compiles a copy of `XzEnc.c` with a fix for `Xz_Encode`, which used pointers
that were not set when block headers had to store the sizes.

For every version `build.rs` compiles a copy of `LzmaEnc.c` with four changes:

- In the fast mode the encoder could write an LZMA2 chunk of more than 2 MiB, which cannot be decoded.
  The fix limits how far it goes on before it checks the chunk size.
- `c/LzmaEncStep.c` is added at the end. Its functions code an LZMA stream step by step.
- `c/LzmaEncFlush.c` is added too, with two fields in `CLzmaEnc`. Its functions let the encoder go on
  after it has coded all input for a flush, and change `lc`, `lp` and `pb` at such a point.
- `c/LzmaEncStop.c` is added as well, with three fields in `CLzmaEnc`. It sets a function that can stop
  the encoder in the middle of a chunk. If no function is set, this does not change the output.

It also compiles a copy of `LzFind.c`. `c/LzFindFlush.c` is added at the end, because the flush needs it.
`c/LzFindFast.c` makes the match finders for binary trees faster. On x86-64 and ARM64 they compare 8
bytes at a time. With GCC and Clang, the one for 4-byte hashes also loads hash table entries into the
cache before they are needed. This does not change the output.

`SzArEx_Open` in `9.20` reads and writes out of bounds on damaged archives. Do not call it on
untrusted data.

## Bindings

The bindings are generated in advance, so a build needs a C compiler but not `libclang`. Each SDK
version has four files:

| File | Targets | Difference from `default.rs` |
| --- | --- | --- |
| `default.rs` | Linux, macOS, 64-bit Windows with MinGW | |
| `windows-msvc.rs` | Windows with MSVC, except 32-bit x86 | C enums are signed |
| `windows-gnu-x86.rs` | 32-bit x86 Windows with MinGW | `LzmaCompress` and `LzmaUncompress` are `stdcall` |
| `windows-msvc-x86.rs` | 32-bit x86 Windows with MSVC | both of the above, and the CRC functions and some callback types are `fastcall` |

32-bit and 64-bit targets can share a file because `size_t` is `usize` in the bindings. Targets that
are not in the table use `default.rs`.

To write the files again, or only check that they are up to date, run one of these commands. They
need `libclang`, but no headers of other systems. The first command also removes `.rs` files that no
target uses, and the second reports them.

```bash
cargo run --locked --manifest-path lzma-sdk-c-sys/bindgen/Cargo.toml
cargo run --locked --manifest-path lzma-sdk-c-sys/bindgen/Cargo.toml -- --check
```

The tool generates the bindings for several Linux, macOS and Windows targets, and fails if targets
that share a file need different bindings. CI runs the check.

## Update flow

```bash
python3 -m pip install -r lzma-sdk-c-sys/scripts/requirements.txt
python3 lzma-sdk-c-sys/scripts/import-lzma-sdk.py --all
python3 lzma-sdk-c-sys/scripts/verify-upstream.py --all --download-missing
cargo run --locked --manifest-path lzma-sdk-c-sys/bindgen/Cargo.toml
cargo test
```

The canonical upstream pages are:

- [https://www.7-zip.org/sdk.html](https://www.7-zip.org/sdk.html)
- [https://www.7-zip.org/download.html](https://www.7-zip.org/download.html)

`lzma-sdk-c-sys/src/lib.rs` includes the bindings file that `build.rs` picked and adds a few helpers.
