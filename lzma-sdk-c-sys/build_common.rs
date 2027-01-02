//! SDK versions and bindings files, for `build.rs`, the generator in `bindgen/` and the tests.

/// Cargo feature variables and the SDK versions they select.
pub const FEATURE_VERSIONS: &[(&str, &str)] = &[
    ("CARGO_FEATURE_SDK_9_20", "9.20"),
    ("CARGO_FEATURE_SDK_16_04", "16.04"),
    ("CARGO_FEATURE_SDK_19_00", "19.00"),
    ("CARGO_FEATURE_SDK_23_01", "23.01"),
    ("CARGO_FEATURE_SDK_26_00", "26.00"),
];

/// Turns off multithreading in the SDK. Some structs in the headers depend on it, so `bindgen` and the
/// C compiler must get the same defines.
pub const SINGLE_THREAD_DEFINES: [&str; 2] = ["Z7_ST", "_7ZIP_ST"];

pub fn supports_lzma2_multithread(version: &str) -> bool {
    matches!(version, "19.00" | "23.01" | "26.00")
}

/// Returns the bindings file for a target, relative to `src/bindings`. The arguments have the values
/// of `target_os`, `target_env` and `target_arch`.
///
/// C enums are signed with MSVC and unsigned elsewhere. On 32-bit x86 Windows some SDK functions are
/// `__stdcall`, and with MSVC others are `__fastcall`. All other targets have the same bindings,
/// because pointers and `size_t` keep their Rust types.
pub fn bindings_file(version: &str, os: &str, env: &str, arch: &str) -> String {
    let variant = match (os, env, arch) {
        ("windows", "msvc", "x86") => "windows-msvc-x86",
        ("windows", "msvc", _) => "windows-msvc",
        ("windows", _, "x86") => "windows-gnu-x86",
        _ => "default",
    };
    format!("{version}/{variant}.rs")
}
