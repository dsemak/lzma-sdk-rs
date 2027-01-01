# `lzma-sdk-rs`

Rust wrappers around the official `LZMA SDK`.

The goal of this crate is pretty simple: expose the SDK in a way that feels like normal Rust,
without hiding the low-level pieces you still need when working with raw `LZMA`, `LZMA2`, or `XZ`
streams.

Upstream references:

- SDK page: [https://www.7-zip.org/sdk.html](https://www.7-zip.org/sdk.html)
- Download page: [https://www.7-zip.org/download.html](https://www.7-zip.org/download.html)

This repository is split into a few straightforward parts:

- `src/` with the safe Rust API
- `lzma-sdk-c-sys/` with vendored upstream snapshots, generated FFI bindings, build glue, and import tooling
- `lzma-sdk-c-sys/docs/` with update and source verification notes

## API Overview

There are two ways to use the crate.

- If you want a consistent entry point, start with `Stream` and build owned encoders or decoders from it.
- If you are working directly with format details, use `lzma_sdk::lzma`, `lzma_sdk::lzma2`, or `lzma_sdk::xz`.

That split is intentional. The high-level API keeps the common path simple, while the format
modules still let you get at typed options, raw properties, and per-format state when you need it.

## High-Level Example

```rust
use lzma_sdk::{LzmaAction, Stream, XzOptions};

let stream = Stream::new();
let mut encoder = stream.encoder(XzOptions::default())?;

let input = b"hello from lzma-sdk";
let mut compressed = Vec::new();
let mut encoded_chunk = [0_u8; 64];

let (_, written) = encoder.process(input, &mut encoded_chunk, LzmaAction::Finish)?;
compressed.extend_from_slice(&encoded_chunk[..written]);

while !encoder.is_finished() {
    let (_, written) = encoder.process(&[], &mut encoded_chunk, LzmaAction::Finish)?;
    compressed.extend_from_slice(&encoded_chunk[..written]);
}

let stream = Stream::new();
let mut decoder = stream.decoder()?;
let mut restored = Vec::new();
let mut offset = 0;
let mut decoded_chunk = [0_u8; 64];

loop {
    let action = if offset == compressed.len() {
        LzmaAction::Finish
    } else {
        LzmaAction::Run
    };
    let (consumed, written) = decoder.process(&compressed[offset..], &mut decoded_chunk, action)?;
    offset += consumed;
    restored.extend_from_slice(&decoded_chunk[..written]);
    if decoder.is_finished() {
        break;
    }
}

assert_eq!(restored, input);
# Ok::<(), lzma_sdk::Error>(())
```

## Presets

`Preset` has the levels 0 to 9 of `xz` and their extreme variants, and `from_preset` gives the options
for them. The default of all options is level 6, as in `xz`. Setters after the preset replace single
values.

```rust
use std::num::NonZeroU32;

use lzma_sdk::lzma::{FastBytes, MatchFinder};
use lzma_sdk::xz::Check;
use lzma_sdk::{Decoder, Lzma2Options, LzmaAction, LzmaOptions, Preset, XzOptions};

// Like `xz -1e`.
let options =
    XzOptions::from_preset(Preset::new(1)?.with_extreme(true)).with_check(Check::Crc64);
let compressed = lzma_sdk::xz::compress(b"payload", &options)?.compressed;

let mut decoder = Decoder::new()?;
let mut decoded = [0_u8; 64];
let (_, decoded_len) = decoder.process(&compressed, &mut decoded, LzmaAction::Finish)?;
assert_eq!(&decoded[..decoded_len], b"payload");

// Like `xz --lzma2=preset=1,mf=bt3,nice=100,depth=20`.
let lzma = LzmaOptions::builder()
    .preset(Preset::new(1)?)
    .match_finder(MatchFinder::BinaryTree3)
    .fast_bytes(FastBytes::new(100)?)
    .match_cycles(NonZeroU32::new(20))
    .build();
assert_eq!(lzma.dict_size(), 1 << 20);
let options = XzOptions::default()
    .with_lzma2_options(Lzma2Options::default().with_lzma_options(lzma));
# lzma_sdk::xz::compress(b"payload", &options)?;
# Ok::<(), lzma_sdk::Error>(())
```

The options differ from those of liblzma in these points:

- The SDK has no `hc3` match finder. Level 0 uses `MatchFinder::HashChain4` instead.
- The default check of `XzOptions`, also with a preset, is CRC32. `xz` uses CRC64.
- The nice length, here `FastBytes`, is at least 5. liblzma also accepts 2 to 4.
- The largest dictionary is 1 GiB with `sdk-9-20`, 1.5 GiB with `sdk-16-04` and `sdk-19-00`, and
  3.75 GiB with newer versions.
- `RawEncoder` accepts `lc` and `lp` with a sum of more than 4. liblzma cannot decode such data, so
  `AloneEncoder` refuses these options.

An option that the selected SDK version does not have is an error when the encoder is created. This is
`Error::UnsupportedFeature`. `LzmaOptions::with_reduce_size` needs `sdk-16-04`, `with_hash_out_bits` and
`with_affinity` need `sdk-23-01`, and the other affinity options need `sdk-26-00`.
`XzOptions::with_reduce_size` needs `sdk-19-00`. `Lzma2Options` has two exceptions with `sdk-9-20` and
`sdk-16-04`: the block size has no effect, and the two options for block threads set the same field of
the SDK.

`memory_usage` of `XzOptions`, `Lzma2Options` and `LzmaOptions` returns the most memory that an encoder
with one thread requests. The index of an `XZ` stream, a few bytes for every block, is not included.
`decoder_memory_usage` returns the memory limit that a decoder needs for the output.

## Format-Specific Examples

### Raw `LZMA`

```rust
use lzma_sdk::lzma::{EndMarkerMode, FastBytes};
use lzma_sdk::{LzmaAction, LzmaOptions, LzmaProps, Preset, Stream};

let options = LzmaOptions::builder()
    .preset(Preset::new(4)?)
    .fast_bytes(FastBytes::new(32)?)
    .end_marker(EndMarkerMode::Enabled)
    .build();

let payload = b"example payload".repeat(128);
let stream = Stream::new();
let mut encoder = stream.raw_encoder(options)?;
let props = LzmaProps::decode(&encoder.properties())?;
let mut encoded_chunk = [0_u8; 64];
let mut compressed = Vec::new();

let mut offset = 0;

while !encoder.is_finished() {
    let (consumed, written) =
        encoder.process(&payload[offset..], &mut encoded_chunk, LzmaAction::Finish)?;
    offset += consumed;
    compressed.extend_from_slice(&encoded_chunk[..written]);
}

let stream = Stream::new();
let mut decoder = stream.raw_decoder(&props)?;
let mut restored = Vec::new();
let mut decoded_chunk = [0_u8; 64];
let mut offset = 0;

loop {
    let action = if offset == compressed.len() {
        LzmaAction::Finish
    } else {
        LzmaAction::Run
    };
    let (consumed, written) = decoder.process(&compressed[offset..], &mut decoded_chunk, action)?;
    offset += consumed;
    restored.extend_from_slice(&decoded_chunk[..written]);
    if decoder.is_finished() {
        break;
    }
}

assert_eq!(restored, payload);
# Ok::<(), lzma_sdk::Error>(())
```

### `LZMA2`

```rust
use lzma_sdk::{Lzma2Options, LzmaAction, Stream};

let payload = b"lzma2 payload".repeat(256);
let stream = Stream::new();
let mut encoder = stream.lzma2_encoder(Lzma2Options::default())?;
let property = encoder.property();
let mut encoded_chunk = [0_u8; 64];
let mut compressed = Vec::new();

let mut offset = 0;

while !encoder.is_finished() {
    let (consumed, written) =
        encoder.process(&payload[offset..], &mut encoded_chunk, LzmaAction::Finish)?;
    offset += consumed;
    compressed.extend_from_slice(&encoded_chunk[..written]);
}

let stream = Stream::new();
let mut decoder = stream.lzma2_decoder(property)?;
let mut restored = Vec::new();
let mut decoded_chunk = [0_u8; 64];
let mut offset = 0;

loop {
    let action = if offset == compressed.len() {
        LzmaAction::Finish
    } else {
        LzmaAction::Run
    };
    let (consumed, written) = decoder.process(&compressed[offset..], &mut decoded_chunk, action)?;
    offset += consumed;
    restored.extend_from_slice(&decoded_chunk[..written]);
    if decoder.is_finished() {
        break;
    }
}

assert_eq!(restored, payload);
# Ok::<(), lzma_sdk::Error>(())
```

### `XZ`

```rust
use lzma_sdk::{LzmaAction, Stream, XzOptions};

let payload = b"xz payload".repeat(256);
let stream = Stream::new();
let mut encoder = stream.encoder(XzOptions::default())?;
let mut encoded_chunk = [0_u8; 64];
let mut compressed = Vec::new();

let mut offset = 0;

while !encoder.is_finished() {
    let (consumed, written) =
        encoder.process(&payload[offset..], &mut encoded_chunk, LzmaAction::Finish)?;
    offset += consumed;
    compressed.extend_from_slice(&encoded_chunk[..written]);
}

let stream = Stream::new();
let mut decoder = stream.decoder()?;
let mut restored = Vec::new();
let mut decoded_chunk = [0_u8; 64];
let mut offset = 0;

loop {
    let action = if offset == compressed.len() {
        LzmaAction::Finish
    } else {
        LzmaAction::Run
    };
    let (consumed, written) = decoder.process(&compressed[offset..], &mut decoded_chunk, action)?;
    offset += consumed;
    restored.extend_from_slice(&decoded_chunk[..written]);
    if decoder.is_finished() {
        break;
    }
}

assert_eq!(restored, payload);
# Ok::<(), lzma_sdk::Error>(())
```

`Decoder` reads the container itself, so it behaves in the same way with every SDK version. By default
it accepts several streams with padding after them, as `xz` does. It is finished when the caller passes
`LzmaAction::Finish` and the input ends after a stream. `DecoderOptions` can change this:

```rust
use lzma_sdk::{CheckNotice, DecoderOptions, Error, LzmaAction, Stream, XzOptions};

let compressed = lzma_sdk::xz::compress(b"xz payload", &XzOptions::default())?.compressed;

let options = DecoderOptions::new()
    .with_memory_limit(1 << 20)
    .with_concatenated(false)
    .with_tell_any_check(true);
let mut decoder = Stream::new().decoder_with_options(options)?;
let mut decoded = [0_u8; 64];
let mut offset = 0;
let mut decoded_len = 0;

while !decoder.is_finished() {
    match decoder.process(&compressed[offset..], &mut decoded[decoded_len..], LzmaAction::Finish) {
        Ok((consumed, written)) => {
            offset += consumed;
            decoded_len += written;
        }
        // The decoder goes on at the same place after the limit was raised.
        Err(Error::MemoryLimit { required, .. }) => decoder.set_memory_limit(required)?,
        Err(error) => return Err(error),
    }
    // The call stops after the stream header. 1 is the ID of CRC32.
    if let Some(notice) = decoder.check_notice() {
        assert_eq!(notice, CheckNotice::Check(1));
    }
}

assert_eq!(&decoded[..decoded_len], b"xz payload");
# Ok::<(), lzma_sdk::Error>(())
```

The memory limit is compared with what the block header asks for, before the memory is allocated.
`memory_usage()` of the decoder returns this number. `with_ignore_check(true)` skips the integrity checks
of the blocks. A stream with a reserved check ID is decoded without verification, and
`with_tell_unsupported_check(true)` makes the decoder tell about it.

These errors of `Decoder::process` say what is wrong with a file. The decoders of the next section use
the same ones:

- `Error::NoArchive`: it does not have the format of the decoder
- `Error::Data`: it is damaged
- `Error::Crc`: the integrity check of a block or a member is wrong
- `Error::Unsupported`: it uses a version, an option or a filter that is not known, or a filter that the
  selected SDK version does not have
- `Error::InputEof`: it is truncated

### `.lz`, `.lzma` and Unknown Files

`AutoDecoder` finds out if a file is an `.xz`, `.lz` or `.lzma` file. `LzipDecoder` and `AloneDecoder` read
only `.lz` and `.lzma` files. There is no `.lz` encoder.

```rust
use lzma_sdk::{AloneEncoder, DecoderOptions, Format, LzmaAction, LzmaOptions, Stream};

let mut encoder = AloneEncoder::new(LzmaOptions::default())?;
let mut file = [0_u8; 100];
let (_, file_len) = encoder.process(b"lzma payload", &mut file, LzmaAction::Finish)?;

let options = DecoderOptions::new().with_memory_limit(64 << 20);
let mut decoder = Stream::new().auto_decoder_with_options(options)?;
let mut decoded = [0_u8; 64];
let (_, decoded_len) = decoder.process(&file[..file_len], &mut decoded, LzmaAction::Finish)?;

assert!(decoder.is_finished());
assert_eq!(decoder.format(), Some(Format::Lzma));
assert_eq!(&decoded[..decoded_len], b"lzma payload");
# Ok::<(), lzma_sdk::Error>(())
```

`DecoderOptions` are the same for `Decoder`, `LzipDecoder` and `AutoDecoder`. `AloneDecoder` has only a
memory limit and the check of `lc` and `lp` described below. The formats differ in what may follow after
the data:

- `.xz`: padding and other streams.
- `.lz`: other members, and then any data. The decoder is finished at the first byte that cannot be a part
  of the magic bytes `LZIP` and does not consume it.
- `.lzma`: `AloneDecoder` is finished after the stream and leaves the rest. For `AutoDecoder` other data is
  an error.

With `with_concatenated(false)` a decoder is finished after the first stream and leaves the rest.

A `.lzma` file has no magic bytes, so `AutoDecoder` refuses files with an unlikely header, as
`liblzma` does. `AloneDecoder` reads them. `AloneDecoder::with_lc_lp_check` refuses only files with a sum of
`lc` and `lp` of more than 4, which `xz` does not read either.

### Listing `.xz` Files

`FileIndex` has the sizes and offsets of all streams and blocks of a file, which `xz --list` shows. The
compressed data is not decoded.

```rust
use std::io::Cursor;

use lzma_sdk::xz::{BlockHeader, Check};
use lzma_sdk::{FileIndex, XzOptions};

let options = XzOptions::default().with_check(Check::Crc64).with_block_size(1 << 16);
let file = lzma_sdk::xz::compress(&[7; 100_000], &options)?.compressed;

// Any type with `Read` and `Seek`, such as `File`, and a memory limit in bytes.
let index = FileIndex::from_reader(Cursor::new(&file), 1 << 20)?;
assert_eq!(index.stream_count(), 1);
assert_eq!(index.file_size(), file.len() as u64);

for block in index.blocks() {
    println!("{} {} {}", block.number_in_file, block.total_size, block.uncompressed_size);
}

// The block with the byte at offset 70000 of the uncompressed data, and what its header says.
let block = index.find_block(70_000).unwrap();
assert_eq!(block.number_in_file, 2);
let header = BlockHeader::parse(&file[block.compressed_offset as usize..], Check::Crc64.id())?;
println!("{} bytes to decode it", header.memory_usage());
# Ok::<(), lzma_sdk::Error>(())
```

`FileInfoDecoder` does the same without I/O of its own. Its `process` method takes bytes of the file and
returns `FileInfoStatus::Seek` when it needs another part. `IndexDecoder` reads the index of one stream.
Both have a memory limit that can be raised after `Error::MemoryLimit`. A block takes 16 bytes of memory.

### Several Threads

`ThreadedEncoder` cuts the input into blocks and compresses them in several threads. The output is the
same for any number of threads. With a memory limit it uses fewer threads if the limit is too low for all
of them, and `threads()` returns how many are left. If the limit is too low for one thread, the error is
`Error::MemoryLimit` with the memory that is needed.

```rust
use std::num::NonZeroU32;
use std::time::Duration;

use lzma_sdk::{LzmaAction, Preset, Stream, ThreadedOptions, XzOptions};

let payload = b"xz payload".repeat(100_000);
let options = ThreadedOptions::new(
    XzOptions::from_preset(Preset::new(1)?),
    NonZeroU32::new(4).unwrap(),
)
.with_memory_limit(512 << 20)
.with_timeout(Duration::from_millis(300));

let stream = Stream::new();
let mut encoder = stream.threaded_encoder(options)?;
let mut encoded_chunk = [0_u8; 4096];
let mut compressed = Vec::new();
let mut offset = 0;

while !encoder.is_finished() {
    // After the timeout the call returns `(0, 0)`, so that the caller can show the progress.
    let (consumed, written) =
        encoder.process(&payload[offset..], &mut encoded_chunk, LzmaAction::Finish)?;
    offset += consumed;
    compressed.extend_from_slice(&encoded_chunk[..written]);
    let (_coded, _made) = encoder.progress();
}

assert_eq!(encoder.progress(), (payload.len() as u64, compressed.len() as u64));
# Ok::<(), lzma_sdk::Error>(())
```

Without a block size a block has 3 times the dictionary size, but at least 1 MiB. Every thread needs an
encoder and memory for two blocks. `ThreadedOptions::memory_usage` returns the most memory that the
encoder requests. The index, the stacks of the threads and the overhead of the system allocator are not
included, so the process can use somewhat more. `LzmaAction::SyncFlush` is not supported, and
`LzmaAction::FullBarrier` is complete when the threads have all input.

`ThreadedDecoder` decodes the blocks of an `.xz` file in several threads. The output and the errors are
the same as those of `Decoder`. A thread can only decode a block that has its sizes in the header, as in
files from `ThreadedEncoder` and `xz -T`. The decoder uses at most 256 threads.

```rust
use std::num::NonZeroU32;

use lzma_sdk::{
    DecoderOptions, LzmaAction, Preset, Stream, ThreadedDecoderOptions, XzOptions,
};

let data = b"xz payload".repeat(300_000);
let options = XzOptions::from_preset(Preset::new(1)?)
    .with_block_size(1 << 20)
    .with_force_write_sizes_in_header(true);
let compressed = lzma_sdk::xz::compress(&data, &options)?.compressed;

let options = ThreadedDecoderOptions::new(
    DecoderOptions::new().with_memory_limit(1 << 30),
    NonZeroU32::new(4).unwrap(),
)
.with_threading_memory_limit(256 << 20);
let mut decoder = Stream::new().threaded_decoder(options)?;
let mut decoded_chunk = [0_u8; 4096];
let mut restored = Vec::new();
let mut offset = 0;

while !decoder.is_finished() {
    let (consumed, written) =
        decoder.process(&compressed[offset..], &mut decoded_chunk, LzmaAction::Finish)?;
    offset += consumed;
    restored.extend_from_slice(&decoded_chunk[..written]);
}

assert!(restored == data);
# Ok::<(), lzma_sdk::Error>(())
```

There are two memory limits. The one of `DecoderOptions` is never exceeded, and a block that needs more
fails with `Error::MemoryLimit`. The threading limit never fails, it only makes the decoder use fewer
threads. It has no default, so set one: the file decides how large its blocks are, and every block in
work needs memory for its input, its output and its dictionary. The stacks of the threads are not
included in either limit.

Blocks without sizes, blocks that do not fit in the threading limit, and all blocks with only one thread
are decoded in the direct mode. This uses the thread of the caller and needs as much memory as `Decoder`.

### Filters

Filters change the data before `LZMA` or `LZMA2`, so that executable code or tables compress better.
The encoders take up to three of them, in the order in which they are applied. A branch filter can have
a start offset.

```rust
use lzma_sdk::{
    BranchFilter, Filter, Lzma2Decoder, Lzma2Encoder, Lzma2Options, LzmaAction, XzOptions,
};

let filters = [
    Filter::from(BranchFilter::X86),
    Filter::Branch { filter: BranchFilter::Arm, start_offset: 0x1000 },
    Filter::Delta { distance: 4 },
];

// A `.xz` stream lists its filters, so `Decoder` finds them there.
let options = XzOptions::default().with_filters(&filters);
let compressed = lzma_sdk::xz::compress(b"payload", &options)?;
assert!(compressed.compressed.len() > 32);

// A raw stream does not, so the decoder needs the same list.
let mut encoder = Lzma2Encoder::with_filters(Lzma2Options::default(), &filters)?;
let mut encoded = [0_u8; 64];
let (_, encoded_len) = encoder.process(b"payload", &mut encoded, LzmaAction::Finish)?;
assert!(encoder.is_finished());

let mut decoder = Lzma2Decoder::with_filters(encoder.property(), &filters)?;
let mut decoded = [0_u8; 64];
let (_, decoded_len) =
    decoder.process(&encoded[..encoded_len], &mut decoded, LzmaAction::Finish)?;
assert_eq!(&decoded[..decoded_len], b"payload");
# Ok::<(), lzma_sdk::Error>(())
```

### Filter Strings

`FilterChain` reads and writes filter chains in the syntax of `xz --filters`. The messages and positions
of errors are those of liblzma. The options in a string have a type of their own, because liblzma
accepts a few values that the SDK does not have. `to_xz_options` and `to_lzma2_options` replace them.

```rust
use lzma_sdk::filter_string::{list_filters, FilterSet, ShownOptions, Style};
use lzma_sdk::{Decoder, DecoderOptions, FilterChain, LzmaAction};

let chain = FilterChain::parse("x86 delta:dist=4 lzma2:preset=1,dict=3MiB", FilterSet::Xz)?;
let compressed = lzma_sdk::xz::compress(b"payload", &chain.to_xz_options()?)?.compressed;

// A decoder with this limit can read the file.
let options = DecoderOptions::new().with_memory_limit(chain.decoder_memory_usage()?);
let mut decoder = Decoder::with_options(options)?;
let mut decoded = [0_u8; 64];
let (_, decoded_len) = decoder.process(&compressed, &mut decoded, LzmaAction::Finish)?;
assert_eq!(&decoded[..decoded_len], b"payload");

let style = Style::new(ShownOptions::Decoder).with_long_options(true);
assert_eq!(chain.print(style), "--x86 --delta=dist=4 --lzma2=dict=3MiB");

// The list in `xz --filters-help`.
println!("{}", list_filters(FilterSet::Xz, Style::new(ShownOptions::Encoder)));
# Ok::<(), Box<dyn std::error::Error>>(())
```

`FilterChain::from(&block_header)` gives the chain of a block in an `.xz` file. Print it with
`ShownOptions::Decoder`, because the header does not have the other options.

### CPU Threads And RAM

`hardware::cpu_threads` and `hardware::total_memory` help to choose the number of threads and memory
limits. On Linux the memory is not more than the cgroup v2 limits of the process. Both ask the system on
each call and return `None` if the value is not known.

```rust
use lzma_sdk::hardware;

let threads = hardware::cpu_threads().unwrap_or(1);
let memory_limit = hardware::total_memory().map(|size| size / 4);
# assert!(threads > 0 && memory_limit != Some(0));
```

## Notes

- Raw `LZMA` gives you typed props plus the usual tuning knobs like algorithm, match finder, fast bytes,
  and end-marker handling.
- `properties()` of the raw `LZMA` encoder and `property()` of the `LZMA2` encoder return what a
  decoder needs. They are known before the first call of `process`.
- `lzma2::compress` and `xz::compress` compress a slice with one call.
- Raw `LZMA` streams without an end marker are awkward to decode when the size is unknown, so the
  reliable path is to use an end marker.
- All encoders write output while input arrives, and their memory use does not depend on the size of
  the input. The `XZ` encoder also keeps a few bytes for every block. With
  `XzOptions::with_force_write_sizes_in_header` and a block size it keeps each compressed block in
  memory until the block is complete. Decoding is always incremental.
- The `XZ` encoder supports all four checks, block sizes and filter chains with every SDK version. The
  ARM64 filter needs `sdk-23-01` or newer, and the RISC-V filter needs `sdk-26-00`, for encoding and for
  decoding.
- `RawDecoder::with_filters` needs either an end marker in the stream or the size of the data.
- `process` may use only a part of the input. Repeat the call with the rest.
- `LzmaAction::Finish` tells an encoder or a decoder that no more input follows. The output buffer may
  be of any size: keep calling `process` until `is_finished()` returns `true`. A truncated stream ends
  with `Error::InputEof`. For a damaged stream `process` first returns what it has decoded and then
  the error.
- `LzmaAction::SyncFlush` writes all input so far, so that a reader can decode it, and keeps the
  dictionary. The `LZMA2` and the `XZ` encoder support it, but not with branch filters or with sizes in
  the block headers. `LzmaAction::FullFlush` and `LzmaAction::FullBarrier` end the current `XZ` block.
  Repeat the call with the same action until `is_flushed()` returns `true`. With a binary tree match
  finder no matches start in the last bytes before a sync flush, up to the number of fast bytes, so
  many small flushes make the output larger.
- `Encoder::update_filters` sets other `LZMA2` options and filters for the next blocks. In the middle
  of a block, and with `Lzma2Encoder::update_options`, only `lc`, `lp` and `pb` can change after a sync
  flush.
- `Archive` reads `.7z` files with `sdk-16-04` or newer. The header parser of SDK 9.20 is not safe on
  damaged files, so with `sdk-9-20` opening an archive returns `Error::UnsupportedFeature`. Use
  `ArchiveLimits` for files from untrusted sources.
- The vendored SDK is built in single-thread mode. Its own thread options, such as
  `XzOptions::with_num_total_threads`, do not start threads and do not change the output. Only
  `ThreadedEncoder` and `ThreadedDecoder` use several threads.

## Building

The build needs a C compiler. The Rust bindings are part of the repository, so `libclang` is not
needed.

## Feature Flags

Pick exactly one mirrored SDK version feature:

- `sdk-9-20`
- `sdk-16-04`
- `sdk-19-00`
- `sdk-23-01`
- `sdk-26-00`

The default is `sdk-26-00`. These features are mutually exclusive.

## Updating The Vendored SDK

If you need to refresh the vendored SDK or verify where a snapshot came from:

- see `lzma-sdk-c-sys/README.md` for the mirror layout and import flow
- see `lzma-sdk-c-sys/docs/UPDATE.md` and `lzma-sdk-c-sys/docs/SOURCE-VERIFICATION.md` for the
  operational details

## License

According to the official SDK page, the upstream `LZMA SDK` is in the public domain.

This repository follows the same model. See `LICENSE`.
