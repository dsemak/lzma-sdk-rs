use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

const FEATURE_VERSIONS: &[(&str, &str)] = &[
    ("CARGO_FEATURE_SDK_9_20", "9.20"),
    ("CARGO_FEATURE_SDK_16_04", "16.04"),
    ("CARGO_FEATURE_SDK_19_00", "19.00"),
    ("CARGO_FEATURE_SDK_23_01", "23.01"),
    ("CARGO_FEATURE_SDK_26_00", "26.00"),
];

/// Turns off multithreading in the SDK. Some structs in the headers depend on it, so `bindgen` and the
/// C compiler must get the same defines.
const SINGLE_THREAD_DEFINES: [&str; 2] = ["Z7_ST", "_7ZIP_ST"];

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

fn supports_lzma2_multithread(version: &str) -> bool {
    matches!(version, "19.00" | "23.01" | "26.00")
}

fn collect_existing_sources(c_root: &Path, files: &[&str]) -> Vec<PathBuf> {
    files
        .iter()
        .map(|file| c_root.join(file))
        .filter(|path| path.exists())
        .collect()
}

/// A replacement in an SDK source file: the original text, which must occur once, and the fixed one.
type Fix = (&'static str, &'static str);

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
const ARC_IN_FIXES: [Fix; 1] = [(
    "{ if ((size) == 0) p = NULL; else { MY_ALLOC_AND_CPY(",
    "{ if ((size) == 0) to = NULL; else { MY_ALLOC_AND_CPY(",
)];

/// Writes a copy of an SDK source file with `fixes` applied to `out_dir` and returns its path.
fn write_fixed_source(c_root: &Path, out_dir: &Path, name: &str, fixes: &[Fix]) -> PathBuf {
    let mut source = fs::read_to_string(c_root.join(name))
        .unwrap_or_else(|error| panic!("failed to read the SDK {name}: {error}"));
    for (original, fixed) in fixes {
        assert_eq!(
            source.matches(original).count(),
            1,
            "`{original}` must occur once in {name}"
        );
        source = source.replace(original, fixed);
    }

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
    let wrapper = out_dir.join("lzma-sdk-wrapper.h");
    let supports_lzma2_mt = supports_lzma2_multithread(version);

    println!("cargo:rerun-if-changed={}", c_root.display());
    println!("cargo:rustc-env=LZMA_SDK_SYS_VERSION={version}");

    let mut wrapper_headers = vec![
        "#include \"Alloc.h\"",
        "#include \"7z.h\"",
        "#include \"7zCrc.h\"",
        "#include \"Delta.h\"",
        "#include \"LzmaLib.h\"",
        "#include \"LzmaEnc.h\"",
        "#include \"LzmaDec.h\"",
        "#include \"Lzma2Enc.h\"",
        "#include \"Lzma2Dec.h\"",
        "#include \"Sha256.h\"",
        "#include \"Xz.h\"",
        "#include \"XzCrc64.h\"",
        "#include \"XzEnc.h\"",
        "#include \"Bra.h\"",
    ];

    if supports_lzma2_mt {
        wrapper_headers.push("#include \"Lzma2DecMt.h\"");
    }

    fs::write(&wrapper, wrapper_headers.join("\n"))
        .expect("failed to write bindgen wrapper header");

    let mut bindings = bindgen::Builder::default()
        .header(wrapper.display().to_string())
        .clang_arg(format!("-I{}", c_root.display()))
        .clang_args(SINGLE_THREAD_DEFINES.map(|name| format!("-D{name}=1")))
        .allowlist_function("Lzma.*")
        .allowlist_function("SeqInStream.*")
        .allowlist_function("Look.*")
        .allowlist_function("Sz.*")
        .allowlist_function("Crc.*")
        .allowlist_function("Delta.*")
        .allowlist_function("Sha256.*")
        .allowlist_function("Xz.*")
        .allowlist_function("Xzs.*")
        .allowlist_function("x86_Convert")
        .allowlist_function("ARM_Convert")
        .allowlist_function("ARMT_Convert")
        .allowlist_function("PPC_Convert")
        .allowlist_function("SPARC_Convert")
        .allowlist_function("IA64_Convert")
        .allowlist_function("z7_.*")
        .allowlist_var("k7zSignature")
        .allowlist_var("LZMA.*")
        .allowlist_var("SHA256.*")
        .allowlist_var("SZ_.*")
        .allowlist_var("XZ_.*")
        .allowlist_var("g_Alloc")
        .allowlist_var("g_AlignedAlloc")
        .allowlist_type("SRes")
        .allowlist_type("SizeT")
        .allowlist_type("UInt16")
        .allowlist_type("UInt64")
        .allowlist_type("ISzAlloc")
        .allowlist_type("ISzAllocPtr")
        .allowlist_type("ISeqInStream")
        .allowlist_type("ISeqInStreamPtr")
        .allowlist_type("ISeqOutStream")
        .allowlist_type("ISeqOutStreamPtr")
        .allowlist_type("ISeekInStream")
        .allowlist_type("ISeekInStreamPtr")
        .allowlist_type("ILookInStream")
        .allowlist_type("ILookInStreamPtr")
        .allowlist_type("ICompressProgress")
        .allowlist_type("ICompressProgressPtr")
        .allowlist_type("CLookToRead")
        .allowlist_type("CLookToRead2")
        .allowlist_type("CSz.*")
        .allowlist_type("CSha256")
        .allowlist_type("CLzma.*")
        .allowlist_type("ELzma.*")
        .allowlist_type("CXzs")
        .allowlist_type("CXzStream")
        .allowlist_type("CXzBlock")
        .allowlist_type("CXzBlockSizes")
        .allowlist_type("CXzCheck")
        .allowlist_type("CXz.*")
        .allowlist_type("ECoder.*")
        .use_core()
        .layout_tests(false)
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .raw_line("pub const SDK_VERSION: &str = env!(\"LZMA_SDK_SYS_VERSION\");");

    if supports_lzma2_mt {
        bindings = bindings.allowlist_type("CLzma2DecMt.*");
    }

    let bindings = bindings
        .generate()
        .expect("failed to generate LZMA SDK bindings");

    bindings
        .write_to_file(out_dir.join("bindings.rs"))
        .expect("failed to write generated bindings");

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
            "LzFind.c",
            "Lzma2Dec.c",
            "Lzma2Enc.c",
            "LzmaDec.c",
            "LzmaEnc.c",
            "LzmaLib.c",
            "Sha256.c",
            "Xz.c",
            "XzCrc64.c",
            "XzEnc.c",
            "XzIn.c",
        ],
    );

    if matches!(version, "9.20" | "16.04") {
        sources.push(write_fixed_source(
            &c_root,
            &out_dir,
            "XzDec.c",
            &XZ_DEC_FIXES,
        ));
    } else {
        sources.push(c_root.join("XzDec.c"));
    }

    if version == "16.04" {
        sources.push(write_fixed_source(
            &c_root,
            &out_dir,
            "7zArcIn.c",
            &ARC_IN_FIXES,
        ));
    } else {
        sources.extend(collect_existing_sources(&c_root, &["7zArcIn.c"]));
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

    let mut build = cc::Build::new();
    build.include(&c_root).files(sources).warnings(false);
    for name in SINGLE_THREAD_DEFINES {
        build.define(name, "1");
    }
    build.compile("lzma-sdk");
}
