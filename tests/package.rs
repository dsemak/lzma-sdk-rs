//! Checks which files go into the published packages.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

const SDK_VERSIONS: [&str; 5] = ["9.20", "16.04", "19.00", "23.01", "26.00"];

/// Files that every package has. Cargo writes the last three itself.
const COMMON_FILES: [&str; 5] = [
    "LICENSE",
    "README.md",
    "Cargo.lock",
    "Cargo.toml",
    "Cargo.toml.orig",
];

fn packaged_files(package: &str) -> BTreeSet<String> {
    let output = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["package", "--list", "--allow-dirty", "--offline", "-p"])
        .arg(package)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.replace('\\', "/"))
        // Cargo adds this file only inside a git checkout.
        .filter(|file| file != ".cargo_vcs_info.json")
        .collect()
}

/// Compares by difference, because the full lists are too long to read in a failure message.
fn assert_packaged(package: &str, expected: &BTreeSet<String>) {
    let packaged = packaged_files(package);
    let extra: Vec<_> = packaged.difference(expected).collect();
    let missing: Vec<_> = expected.difference(&packaged).collect();
    assert!(
        extra.is_empty() && missing.is_empty(),
        "{package}: extra files {extra:?}, missing files {missing:?}"
    );
}

/// Adds the files in `dir` with one of `extensions` to `files`, relative to `root`.
fn add_files(
    files: &mut BTreeSet<String>,
    root: &Path,
    dir: &str,
    extensions: &[&str],
    recursive: bool,
) {
    for entry in fs::read_dir(root.join(dir)).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{dir}/{}", entry.file_name().to_str().unwrap());
        if entry.file_type().unwrap().is_dir() {
            if recursive {
                add_files(files, root, &path, extensions, recursive);
            }
        } else if extensions
            .iter()
            .any(|extension| path.ends_with(&format!(".{extension}")))
        {
            files.insert(path);
        }
    }
}

#[test]
fn safe_crate_has_only_its_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut expected: BTreeSet<String> = COMMON_FILES.map(String::from).into();
    add_files(&mut expected, root, "src", &["rs"], true);

    assert_packaged("lzma-sdk", &expected);
}

#[test]
fn sys_crate_has_only_the_files_of_the_build() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("lzma-sdk-c-sys");
    let mut expected: BTreeSet<String> = COMMON_FILES.map(String::from).into();
    expected.extend(["build.rs", "build_common.rs"].map(String::from));
    add_files(&mut expected, &root, "src", &["rs"], true);
    add_files(&mut expected, &root, "c", &["c"], false);
    for version in SDK_VERSIONS {
        let dir = format!("lzma-sdk/{version}/C");
        add_files(&mut expected, &root, &dir, &["c", "h"], false);
    }

    assert_packaged("lzma-sdk-c-sys", &expected);
}
