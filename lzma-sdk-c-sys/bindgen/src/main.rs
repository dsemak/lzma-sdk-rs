//! Writes the committed bindings of `lzma-sdk-c-sys`, or compares them with the SDK headers.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use bindgen::{Builder, Formatter, RustTarget};

#[path = "../../build_common.rs"]
mod build_common;

use build_common::{
    bindings_file, supports_lzma2_multithread, FEATURE_VERSIONS, SINGLE_THREAD_DEFINES,
};

/// The minor version of `rust-version` in the workspace.
const RUST_MINOR: u64 = 82;

struct Target {
    clang: &'static str,
    os: &'static str,
    env: &'static str,
    arch: &'static str,
}

const fn target(
    clang: &'static str,
    os: &'static str,
    env: &'static str,
    arch: &'static str,
) -> Target {
    Target {
        clang,
        os,
        env,
        arch,
    }
}

/// Targets that share a bindings file must give the same bindings.
const TARGETS: &[Target] = &[
    target("x86_64-unknown-linux-gnu", "linux", "gnu", "x86_64"),
    target("aarch64-unknown-linux-gnu", "linux", "gnu", "aarch64"),
    target("i686-unknown-linux-gnu", "linux", "gnu", "x86"),
    target("armv7-unknown-linux-gnueabihf", "linux", "gnu", "arm"),
    target("riscv64-unknown-linux-gnu", "linux", "gnu", "riscv64"),
    target("s390x-unknown-linux-gnu", "linux", "gnu", "s390x"),
    target("x86_64-unknown-linux-musl", "linux", "musl", "x86_64"),
    target("x86_64-apple-darwin", "macos", "", "x86_64"),
    target("arm64-apple-darwin", "macos", "", "aarch64"),
    target("x86_64-pc-windows-gnu", "windows", "gnu", "x86_64"),
    target("aarch64-pc-windows-gnu", "windows", "gnu", "aarch64"),
    target("i686-pc-windows-gnu", "windows", "gnu", "x86"),
    target("x86_64-pc-windows-msvc", "windows", "msvc", "x86_64"),
    target("aarch64-pc-windows-msvc", "windows", "msvc", "aarch64"),
    target("i686-pc-windows-msvc", "windows", "msvc", "x86"),
];

const HEADERS: &[&str] = &[
    "Alloc.h",
    "7z.h",
    "7zCrc.h",
    "Delta.h",
    "LzmaLib.h",
    "LzmaEnc.h",
    "LzmaDec.h",
    "Lzma2Enc.h",
    "Lzma2Dec.h",
    "Sha256.h",
    "Xz.h",
    "XzCrc64.h",
    "XzEnc.h",
    "Bra.h",
];

fn generate(sys_dir: &Path, version: &str, clang_target: &str) -> Result<String, Box<dyn Error>> {
    let tool_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let c_root = sys_dir.join("lzma-sdk").join(version).join("C");
    let supports_lzma2_mt = supports_lzma2_multithread(version);

    let mut wrapper: String = HEADERS
        .iter()
        .map(|header| format!("#include \"{header}\"\n"))
        .collect();
    if supports_lzma2_mt {
        wrapper.push_str("#include \"Lzma2DecMt.h\"\n");
    }

    let mut builder = Builder::default()
        .header_contents("lzma-sdk-wrapper.h", &wrapper)
        .clang_arg(format!("--target={clang_target}"))
        // System headers for other targets are rarely installed. The SDK needs only a few types
        // from them, and `include/` defines those with the types built into clang.
        .clang_arg("-nostdinc")
        .clang_arg(format!("-I{}", tool_dir.join("include").display()))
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
        .rust_target(RustTarget::stable(RUST_MINOR, 0).map_err(|error| error.to_string())?)
        .formatter(Formatter::Prettyplease);
    if supports_lzma2_mt {
        builder = builder.allowlist_type("CLzma2DecMt.*");
    }

    Ok(builder.generate()?.to_string())
}

/// Generates the bindings of every SDK version for every target, by file name.
fn generate_all(sys_dir: &Path) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    for (_, version) in FEATURE_VERSIONS {
        for target in TARGETS {
            let file = bindings_file(version, target.os, target.env, target.arch);
            let bindings = generate(sys_dir, version, target.clang)
                .map_err(|error| format!("SDK {version}, {}: {error}", target.clang))?;
            if let Some(other) = files.get(&file) {
                if *other != bindings {
                    return Err(format!("{} needs bindings other than {file}", target.clang).into());
                }
            } else {
                files.insert(file, bindings);
            }
        }
    }
    Ok(files)
}

fn is_up_to_date(path: &Path, bindings: &str) -> bool {
    // Git may check the files out with CRLF.
    fs::read_to_string(path).is_ok_and(|committed| committed.replace("\r\n", "\n") == bindings)
}

/// Returns the `.rs` files in the version directories that are not in `files`.
fn stale_files(
    bindings_dir: &Path,
    files: &BTreeMap<String, String>,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut stale = Vec::new();
    for version_dir in fs::read_dir(bindings_dir)? {
        let version_dir = version_dir?;
        if !version_dir.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(version_dir.path())? {
            let name = entry?.file_name();
            let file = format!(
                "{}/{}",
                version_dir.file_name().to_string_lossy(),
                name.to_string_lossy()
            );
            if file.ends_with(".rs") && !files.contains_key(&file) {
                stale.push(file);
            }
        }
    }
    stale.sort();
    Ok(stale)
}

fn run(check: bool) -> Result<(), Box<dyn Error>> {
    let sys_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let bindings_dir = sys_dir.join("src").join("bindings");

    let files = generate_all(&sys_dir)?;
    let mut outdated = Vec::new();
    for (file, bindings) in &files {
        let path = bindings_dir.join(file);
        if check {
            if !is_up_to_date(&path, bindings) {
                outdated.push(file.clone());
            }
        } else {
            fs::create_dir_all(path.parent().ok_or("bindings file has no directory")?)?;
            fs::write(&path, bindings)?;
        }
    }

    for file in stale_files(&bindings_dir, &files)? {
        if check {
            outdated.push(file);
        } else {
            fs::remove_file(bindings_dir.join(file))?;
        }
    }

    if outdated.is_empty() {
        Ok(())
    } else {
        Err(format!("outdated files in src/bindings: {}", outdated.join(", ")).into())
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let check = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => false,
        ["--check"] => true,
        _ => {
            eprintln!("usage: lzma-sdk-bindgen [--check]");
            return ExitCode::from(2);
        }
    };

    match run(check) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
