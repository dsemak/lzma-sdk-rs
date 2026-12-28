//! Checks the bindings files of all targets, not only of the one the tests run on.

use std::fs;
use std::path::Path;

#[allow(dead_code)]
#[path = "../build_common.rs"]
mod build_common;

use build_common::{bindings_file, FEATURE_VERSIONS};

/// Returns the ABI of the `extern` block that declares `function`.
fn abi_of<'a>(bindings: &'a str, function: &str) -> Option<&'a str> {
    let (before, _) = bindings.split_once(&format!("pub fn {function}("))?;
    let (_, block) = before.rsplit_once("extern \"")?;
    block.split('"').next()
}

// MSVC gives enums the type `int`, clang and GCC use `unsigned int` when no value is negative.
// `stdcall` and `fastcall` exist only on 32-bit x86, and the SDK headers use `fastcall` only with
// MSVC.
#[test]
fn every_target_gets_its_enum_type_and_calling_conventions() {
    struct Case {
        os: &'static str,
        env: &'static str,
        arch: &'static str,
        enum_type: &'static str,
        lzma_compress: &'static str,
        crc_calc: &'static str,
    }
    let case = |os, env, arch, enum_type, lzma_compress, crc_calc| Case {
        os,
        env,
        arch,
        enum_type,
        lzma_compress,
        crc_calc,
    };
    let cases = [
        case("linux", "gnu", "x86_64", "c_uint", "C", "C"),
        case("linux", "gnu", "x86", "c_uint", "C", "C"),
        case("linux", "musl", "aarch64", "c_uint", "C", "C"),
        case("macos", "", "aarch64", "c_uint", "C", "C"),
        case("freebsd", "", "x86", "c_uint", "C", "C"),
        case("windows", "gnu", "x86_64", "c_uint", "C", "C"),
        case("windows", "gnu", "x86", "c_uint", "stdcall", "C"),
        case("windows", "msvc", "x86_64", "c_int", "C", "C"),
        case("windows", "msvc", "aarch64", "c_int", "C", "C"),
        case("windows", "msvc", "x86", "c_int", "stdcall", "fastcall"),
    ];

    let bindings_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/bindings");
    for (_, version) in FEATURE_VERSIONS {
        for case in &cases {
            let file = bindings_file(version, case.os, case.env, case.arch);
            let name = format!("{}-{}-{}, {file}", case.os, case.env, case.arch);
            let bindings = fs::read_to_string(bindings_dir.join(&file))
                .unwrap_or_else(|error| panic!("{name}: {error}"));

            let enum_type = format!("pub type ELzmaStatus = ::core::ffi::{};", case.enum_type);
            assert!(bindings.contains(&enum_type), "{name}: no `{enum_type}`");
            assert_eq!(
                abi_of(&bindings, "LzmaCompress"),
                Some(case.lzma_compress),
                "{name}: LzmaCompress"
            );
            assert_eq!(
                abi_of(&bindings, "CrcCalc"),
                Some(case.crc_calc),
                "{name}: CrcCalc"
            );
        }
    }
}
