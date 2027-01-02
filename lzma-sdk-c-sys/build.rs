//! Compiles the SDK version that the Cargo feature selects, with fixes for its errors.

use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

#[path = "build_common.rs"]
mod build_common;

use build_common::{
    bindings_file, supports_lzma2_multithread, FEATURE_VERSIONS, SINGLE_THREAD_DEFINES,
};

fn selected_version() -> &'static str {
    let selected: Vec<&str> = FEATURE_VERSIONS
        .iter()
        .filter_map(|(feature, version)| env::var_os(feature).map(|_| *version))
        .collect();

    match selected.as_slice() {
        [version] => version,
        [] => panic!("no SDK version feature selected"),
        _ => panic!("multiple SDK version features selected"),
    }
}

/// Returns a `target_*` value of the target, or an empty string when it is not set.
fn target_cfg(name: &str) -> String {
    env::var(format!("CARGO_CFG_TARGET_{name}")).unwrap_or_default()
}

fn collect_existing_sources(c_root: &Path, files: &[&str]) -> Vec<PathBuf> {
    files
        .iter()
        .map(|file| c_root.join(file))
        .filter(|path| path.exists())
        .collect()
}

/// A replacement in an SDK source file: the original text, which must occur once, and the fixed one.
type Fix<'a> = (&'a str, &'a str);

/// `MixCoder_Free` in SDK 9.20 and 16.04 keeps pointers it has freed. When a later block has a
/// different filter chain, they are freed again, and 9.20 also decodes into the freed buffer.
/// Newer versions clear the pointers.
const XZ_DEC_FIXES: [Fix; 2] = [
    (
        "sc->Free(sc->p, p->alloc);",
        "{ sc->Free(sc->p, p->alloc); sc->p = NULL; }",
    ),
    (
        "p->alloc->Free(p->alloc, p->buf);",
        "{ p->alloc->Free(p->alloc, p->buf); p->buf = NULL; }",
    ),
];

/// `MY_ALLOC_ZE_AND_CPY` in SDK 16.04 clears `p` instead of its `to` parameter. `p` is the archive
/// where the macro is used for file names, so an empty name property leads to a null pointer access.
const ARC_IN_EMPTY_NAMES_FIX: Fix = (
    "{ if ((size) == 0) p = NULL; else { MY_ALLOC_AND_CPY(",
    "{ if ((size) == 0) to = NULL; else { MY_ALLOC_AND_CPY(",
);

/// `SzReadHeader2` accepts the same file property many times. Names and times then leak the arrays of the
/// property before, and each repeat costs time for all files, so a small archive can take minutes to
/// open. The fix refuses a second property of the types that the SDK reads, and of anti items. Padding
/// and other properties that the SDK skips may repeat.
const ARC_IN_REPEAT_FIXES: [Fix; 2] = [
    (
        "const Byte *emptyFiles = NULL;",
        "const Byte *emptyFiles = NULL;
  UInt32 seenTypes = 0;",
    ),
    (
        "if (type >= ((UInt32)1 << 8))",
        "if (type >= k7zIdEmptyStream && type <= k7zIdWinAttrib && type != k7zIdATime)
    {
      const UInt32 typeBit = (UInt32)1 << (unsigned)type;
      if ((seenTypes & typeBit) != 0)
        return SZ_ERROR_ARCHIVE;
      seenTypes |= typeBit;
    }

    if (type >= ((UInt32)1 << 8))",
    ),
];

/// `XzEnc_Encode` in SDK 19.00 and newer keeps a block in `outBufs` if its header needs the sizes. In a
/// build without threads the SDK does not set these pointers before it uses them, and never frees them.
const XZ_ENC_FIXES: [Fix; 2] = [
    (
        "XzEncIndex_Construct(&p->xzIndex);",
        "XzEncIndex_Construct(&p->xzIndex);
  memset(p->outBufs, 0, sizeof(p->outBufs));
  p->outBufSize = 0;",
    ),
    (
        "XzEncIndex_Free(&p->xzIndex, alloc);",
        "XzEncIndex_Free(&p->xzIndex, alloc);
  XzEnc_FreeOutBufs(p);",
    ),
];

/// `LzmaEnc_CodeOneBlock` checks its limits only when the match finder is not ahead of the encoder. In
/// the fast mode it can stay one byte ahead for as long as every next match is better than the one
/// before. An LZMA2 chunk can then grow over 2 MiB, which its header cannot store, and the input that
/// one call reads has no bound. The fix also checks the limits while the match finder is ahead, and
/// keeps its position when the next LZMA2 chunk resets the state. Without limits the call only
/// returns earlier, so the output stays the same.
///
/// This check goes after the encoder has moved past a match.
const LZMA_ENC_LIMIT_CHECK: &str = "
    if (p->fastMode && p->additionalOffset != 0
        && p->matchFinder.GetNumAvailableBytes(p->matchFinderObj) != 0)
    {
      const UInt32 coded = nowPos32 - startPos32;
      if (maxUnpackSize != 0)
      {
        if (coded + LZMA_MATCH_LEN_MAX > maxUnpackSize)
          break;
      }
      else if (coded >= (1 << 17))
      {
        p->nowPos64 += coded;
        return CheckErrors(p);
      }
    }";

/// Keeps the position of the match finder, see [`LZMA_ENC_LIMIT_CHECK`].
const LZMA_ENC_RESET_FIX: Fix = (
    "if (reInit)",
    "if (reInit && p->additionalOffset != 0)
  {
    LzmaEnc_Init(p);
    p->additionalOffset = 1;
  }
  else if (reInit)",
);

/// Clears the fields for a stop, because `LzmaEnc_Create` does not clear the encoder.
const LZMA_ENC_STOP_INIT_FIX: Fix = (
    "RangeEnc_Construct(&p->rc);",
    "RangeEnc_Construct(&p->rc);
  p->isStopped = NULL;
  p->stopData = NULL;
  p->stopped = 0;",
);

/// Asks whether to stop at every position where the encoder looks for matches. The optimizer can look
/// at thousands of positions before it returns, and with many match cycles each of them is slow. After
/// a stop the matches do not matter any more, so the search gets as short as possible. 1 is the
/// smallest number of cycles that works in all versions.
const LZMA_ENC_STOP_CHECK_FIX: Fix = (
    "p->additionalOffset++;",
    "p->additionalOffset++;
  if (p->isStopped && !p->stopped && p->isStopped(p->stopData))
  {
    p->stopped = 1;
    p->matchFinderBase.cutValue = 1;
  }",
);

/// Leaves `LzmaEnc_CodeOneBlock` after a stop. This goes after the encoder has moved past a match.
const LZMA_ENC_STOP_EXIT: &str = "
    if (p->stopped)
    {
      p->nowPos64 += nowPos32 - startPos32;
      return SZ_ERROR_PROGRESS;
    }";

/// Compares matches in the binary trees with `GetMatchLen` from `c/LzFindFast.c`, 8 bytes at a time. The
/// SDK compares single bytes. The first loop is the one of `GetMatchesSpec1`, the second one that of
/// `SkipMatchesSpec`. The output stays the same.
const LZ_FIND_COMPARE_FIXES: [Fix; 2] = [
    (
        "        if (++len != lenLimit && pb[len] == cur[len])
          while (++len != lenLimit)
            if (pb[len] != cur[len])
              break;
",
        "        len = GetMatchLen(pb, cur, len + 1, lenLimit);
",
    ),
    (
        "        while (++len != lenLimit)
          if (pb[len] != cur[len])
            break;
        {
          if (len == lenLimit)
          {
            *ptr1",
        "        len = GetMatchLen(pb, cur, len + 1, lenLimit);
        {
          if (len == lenLimit)
          {
            *ptr1",
    ),
];

/// Returns the original and the fixed text of the start of a match finder `function` in `LzFind.c`. The
/// fix loads the hash table entries of a later position into the cache, see `c/LzFindFast.c`.
fn prefetch_fix(source: &str, function: &str) -> (String, String) {
    const HASH: &str = "HASH4_CALC";
    let start = source
        .find(&format!("{function}("))
        .unwrap_or_else(|| panic!("no {function} in LzFind.c"));
    let end = source[start..]
        .find(HASH)
        .unwrap_or_else(|| panic!("no {HASH} in {function}"));
    let head = &source[start..start + end];
    (
        format!("{head}{HASH}"),
        format!("{head}PREFETCH_HASH4\n  {HASH}"),
    )
}

/// Reads a file from `c/` that goes into a copy of an SDK source file.
fn read_added_source(manifest_dir: &Path, name: &str) -> String {
    let path = manifest_dir.join("c").join(name);
    println!("cargo:rerun-if-changed={}", path.display());
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("failed to read {name}: {error}"))
}

/// Reads an SDK source file with `\n` at the end of lines. The files have `\r\n`, and fixes of more than one
/// line would not match that.
fn read_sdk_source(c_root: &Path, name: &str) -> String {
    fs::read_to_string(c_root.join(name))
        .unwrap_or_else(|error| panic!("failed to read the SDK {name}: {error}"))
        .replace("\r\n", "\n")
}

/// Writes a copy of an SDK source file with `fixes` applied and `added` at its end to `out_dir` and
/// returns its path.
fn write_fixed_source(
    c_root: &Path,
    out_dir: &Path,
    name: &str,
    fixes: &[Fix],
    added: &str,
) -> PathBuf {
    let mut source = read_sdk_source(c_root, name);
    for (original, fixed) in fixes {
        assert_eq!(
            source.matches(original).count(),
            1,
            "`{original}` must occur once in {name}"
        );
        source = source.replace(original, fixed);
    }
    source.push_str(added);

    let path = out_dir.join(name);
    fs::write(&path, source)
        .unwrap_or_else(|error| panic!("failed to write the fixed {name}: {error}"));
    path
}

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let version = selected_version();
    let c_root = manifest_dir.join("lzma-sdk").join(version).join("C");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let supports_lzma2_mt = supports_lzma2_multithread(version);

    println!("cargo:rerun-if-changed={}", c_root.display());
    println!("cargo:rustc-env=LZMA_SDK_C_SYS_VERSION={version}");
    println!(
        "cargo:rustc-env=LZMA_SDK_C_SYS_BINDINGS={}",
        bindings_file(
            version,
            &target_cfg("OS"),
            &target_cfg("ENV"),
            &target_cfg("ARCH")
        )
    );

    let mut sources = collect_existing_sources(
        &c_root,
        &[
            "7zAlloc.c",
            "7zBuf.c",
            "7zBuf2.c",
            "7zCrc.c",
            "7zDec.c",
            "7zIn.c",
            "7zStream.c",
            "Alloc.c",
            "Bcj2.c",
            "Bra.c",
            "Bra86.c",
            "BraIA64.c",
            "CpuArch.c",
            "Delta.c",
            "Lzma2Dec.c",
            "Lzma2Enc.c",
            "LzmaDec.c",
            "LzmaLib.c",
            "Sha256.c",
            "Xz.c",
            "XzCrc64.c",
            "XzIn.c",
        ],
    );

    let finder_source = read_sdk_source(&c_root, "LzFind.c");
    let get_matches = prefetch_fix(&finder_source, "Bt4_MatchFinder_GetMatches");
    let skip = prefetch_fix(&finder_source, "Bt4_MatchFinder_Skip");
    // The last of the includes.
    let include = "#include \"LzHash.h\"";
    let fast = read_added_source(&manifest_dir, "LzFindFast.c");
    let include_fast = format!("{include}\n{fast}");
    sources.push(write_fixed_source(
        &c_root,
        &out_dir,
        "LzFind.c",
        &[
            LZ_FIND_COMPARE_FIXES[0],
            LZ_FIND_COMPARE_FIXES[1],
            (&get_matches.0, &get_matches.1),
            (&skip.0, &skip.1),
            (include, &include_fast),
        ],
        &read_added_source(&manifest_dir, "LzFindFlush.c"),
    ));

    let enc_step = read_added_source(&manifest_dir, "LzmaEncStep.c");
    let enc_stop = read_added_source(&manifest_dir, "LzmaEncStop.c");
    let enc_flush = read_added_source(&manifest_dir, "LzmaEncFlush.c");
    let finder_type = if matches!(version, "9.20" | "16.04" | "19.00") {
        "IMatchFinder"
    } else {
        "IMatchFinder2"
    };
    let finder_field = format!("{finder_type} matchFinder;");
    let added_fields = format!(
        "{finder_field}
  {finder_type} flushFinder;
  UInt32 flushAhead;
  int (*isStopped)(const void *data);
  const void *stopData;
  int stopped;"
    );
    // The last of the two statements that move the encoder.
    let move_end = if matches!(version, "9.20" | "16.04") {
        "nowPos32 += len;"
    } else {
        "p->additionalOffset -= len;"
    };
    let checked_move = format!("{move_end}{LZMA_ENC_STOP_EXIT}{LZMA_ENC_LIMIT_CHECK}");
    sources.push(write_fixed_source(
        &c_root,
        &out_dir,
        "LzmaEnc.c",
        &[
            (move_end, &checked_move),
            LZMA_ENC_RESET_FIX,
            LZMA_ENC_STOP_INIT_FIX,
            LZMA_ENC_STOP_CHECK_FIX,
            (&finder_field, &added_fields),
        ],
        &[enc_step, enc_flush, enc_stop].concat(),
    ));

    if matches!(version, "9.20" | "16.04") {
        sources.push(write_fixed_source(
            &c_root,
            &out_dir,
            "XzDec.c",
            &XZ_DEC_FIXES,
            "",
        ));
    } else {
        sources.push(c_root.join("XzDec.c"));
    }

    if matches!(version, "9.20" | "16.04") {
        sources.push(c_root.join("XzEnc.c"));
    } else {
        sources.push(write_fixed_source(
            &c_root,
            &out_dir,
            "XzEnc.c",
            &XZ_ENC_FIXES,
            "",
        ));
    }

    // SDK 9.20 has its archive reader in `7zIn.c`.
    if version != "9.20" {
        let mut fixes = ARC_IN_REPEAT_FIXES.to_vec();
        if version == "16.04" {
            fixes.push(ARC_IN_EMPTY_NAMES_FIX);
        }
        sources.push(write_fixed_source(
            &c_root,
            &out_dir,
            "7zArcIn.c",
            &fixes,
            "",
        ));
    }

    if supports_lzma2_mt {
        sources.extend(collect_existing_sources(
            &c_root,
            &["MtDec.c", "Lzma2DecMt.c"],
        ));
    }

    for optional in ["7zCrcOpt.c", "XzCrc64Opt.c", "Sha256Opt.c", "LzFindOpt.c"] {
        let path = c_root.join(optional);
        if path.exists() {
            sources.push(path);
        }
    }

    let phys_mem = manifest_dir.join("c").join("PhysMem.c");
    println!("cargo:rerun-if-changed={}", phys_mem.display());
    sources.push(phys_mem);

    let mut build = cc::Build::new();
    build.include(&c_root).files(sources).warnings(false);
    for name in SINGLE_THREAD_DEFINES {
        build.define(name, "1");
    }
    build.compile("lzma-sdk");
}
