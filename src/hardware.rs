//! Number of CPU threads and amount of memory, to choose the number of threads and memory limits.
//!
//! Nothing is kept between calls. Every call asks the system again.

use std::thread;

/// Returns how many threads the process can run at the same time, or `None` if it is not known.
///
/// This is [`std::thread::available_parallelism`], which can be less than the number of CPU cores. On
/// Linux it takes the CPU affinity and the cgroup quotas into account.
pub fn cpu_threads() -> Option<u32> {
    let threads = thread::available_parallelism().ok()?;
    Some(u32::try_from(threads.get()).unwrap_or(u32::MAX))
}

/// Returns the amount of RAM in bytes, or `None` if it is not known.
///
/// On Linux this is not more than the `memory.max` limits of cgroup v2 that apply to the process.
pub fn total_memory() -> Option<u64> {
    // SAFETY: The function has no parameters and only asks the system.
    let physical = unsafe { lzma_sdk_c_sys::LzmaSdkRs_GetPhysicalMemory() };
    if physical == 0 {
        return None;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(limit) = cgroup::memory_limit(std::path::Path::new("/")) {
        return Some(physical.min(limit));
    }
    Some(physical)
}

/// Memory limits of cgroup v2.
#[cfg(any(test, target_os = "linux", target_os = "android"))]
mod cgroup {
    use std::fs::File;
    use std::io::Read;
    use std::path::Path;

    /// Largest size of the file with the path of the group. Linux limits paths to this size.
    const MAX_PATH_FILE_SIZE: u64 = 4096;

    /// Largest size of a file with a limit, which has one short line.
    const MAX_LIMIT_FILE_SIZE: u64 = 64;

    /// Returns the lowest limit of the group of this process and all its parents. `root` is the root
    /// directory of the system.
    pub(super) fn memory_limit(root: &Path) -> Option<u64> {
        let groups = read_start(&root.join("proc/self/cgroup"), MAX_PATH_FILE_SIZE)?;
        let group = to_path(parse_group_path(&groups)?)?;
        let base = root.join("sys/fs/cgroup");
        // The last ancestor is the empty path, which is the root group.
        group
            .ancestors()
            .filter_map(|group| {
                let file = base.join(group).join("memory.max");
                // A group without the memory controller does not have the file.
                parse_limit(&read_start(&file, MAX_LIMIT_FILE_SIZE)?)
            })
            .min()
    }

    fn read_start(path: &Path, max_size: u64) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        let file = File::open(path).ok()?;
        file.take(max_size).read_to_end(&mut text).ok()?;
        Some(text)
    }

    /// Returns the path of the group relative to the root group, from the text of `/proc/self/cgroup`.
    /// The names of groups can have any bytes.
    ///
    /// With only cgroup v2 the text is one line, `0::/path`. Returns `None` for anything else, and if the
    /// path could leave the directory of the groups.
    fn parse_group_path(text: &[u8]) -> Option<&[u8]> {
        let text = text.strip_prefix(b"0::/")?;
        let end = text.iter().position(|byte| *byte == b'\n')?;
        let mut path = &text[..end];
        if path.split(|byte| *byte == b'/').any(|name| name == b"..") {
            return None;
        }
        while let Some(rest) = path.strip_prefix(b"/") {
            path = rest;
        }
        Some(path)
    }

    #[cfg(unix)]
    fn to_path(bytes: &[u8]) -> Option<&Path> {
        use std::os::unix::ffi::OsStrExt;

        Some(Path::new(std::ffi::OsStr::from_bytes(bytes)))
    }

    /// Only for the tests, because other systems have no cgroups.
    #[cfg(not(unix))]
    fn to_path(bytes: &[u8]) -> Option<&Path> {
        std::str::from_utf8(bytes).ok().map(Path::new)
    }

    /// Returns the limit from the text of `memory.max`, or `None` if there is no limit.
    fn parse_limit(text: &[u8]) -> Option<u64> {
        let number = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
        // `parse` also accepts a plus sign.
        if !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        number.parse().ok().filter(|limit| *limit != 0)
    }

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process;

        use super::{memory_limit, parse_group_path, parse_limit};

        /// A directory with the files of a system. It is removed at the end of the test.
        struct Root(PathBuf);

        impl Root {
            fn new(name: &str, group_line: impl AsRef<[u8]>) -> Self {
                let path = std::env::temp_dir().join(format!("lzma-sdk-{name}-{}", process::id()));
                let root = Self(path);
                root.write("proc/self/cgroup", group_line);
                root
            }

            fn write(&self, path: &str, text: impl AsRef<[u8]>) {
                let path = self.0.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
        }

        impl Drop for Root {
            fn drop(&mut self) {
                // A directory that stays behind does no harm.
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn the_group_path_is_read_only_with_cgroup_v2() {
            for (text, expected) in [
                ("0::/\n", Some("")),
                ("0::/a/b.slice\n", Some("a/b.slice")),
                ("0::/a..b/..c\n", Some("a..b/..c")),
                ("0:://etc\n", Some("etc")),
                ("0::/a\nmore", Some("a")),
                ("0::/a", None),
                ("0::a\n", None),
                ("", None),
                ("1:memory:/a\n0::/a\n", None),
                ("0::/../a\n", None),
                ("0::/a/../b\n", None),
                ("0::/a/..\n", None),
            ] {
                let path = parse_group_path(text.as_bytes());
                assert_eq!(path, expected.map(str::as_bytes), "{text:?}");
            }
            assert_eq!(parse_group_path(b"0::/a\xff/b\n"), Some(&b"a\xff/b"[..]));
        }

        #[test]
        fn only_a_positive_number_is_a_limit() {
            for (text, expected) in [
                ("1\n", Some(1)),
                ("1073741824\n", Some(1 << 30)),
                ("18446744073709551615\n", Some(u64::MAX)),
                ("18446744073709551616\n", None),
                ("max\n", None),
                ("0\n", None),
                ("", None),
                ("\n", None),
                ("123", None),
                ("+5\n", None),
                ("-5\n", None),
                ("5 \n", None),
                ("5\n6\n", None),
                ("5k\n", None),
            ] {
                assert_eq!(parse_limit(text.as_bytes()), expected, "{text:?}");
            }
        }

        #[test]
        fn the_lowest_limit_of_all_parents_counts() {
            let root = Root::new("parents", "0::/a/b/c\n");
            let limit = || memory_limit(&root.0);
            assert_eq!(limit(), None);
            root.write("sys/fs/cgroup/a/b/c/memory.max", "max\n");
            root.write("sys/fs/cgroup/a/other/memory.max", "1\n");
            assert_eq!(limit(), None);
            // `a/b` has no file.
            root.write("sys/fs/cgroup/a/memory.max", "5000\n");
            assert_eq!(limit(), Some(5000));
            root.write("sys/fs/cgroup/a/b/c/memory.max", "6000\n");
            assert_eq!(limit(), Some(5000));
            root.write("sys/fs/cgroup/a/b/c/memory.max", "4000\n");
            assert_eq!(limit(), Some(4000));
            root.write("sys/fs/cgroup/memory.max", "3000\n");
            assert_eq!(limit(), Some(3000));
        }

        #[cfg(unix)]
        #[test]
        fn a_group_name_that_is_not_utf8_does_not_hide_the_limits() {
            let root = Root::new("not-utf8", b"0::/a/\xff\n");
            root.write("sys/fs/cgroup/a/memory.max", "5000\n");
            assert_eq!(memory_limit(&root.0), Some(5000));
        }

        #[test]
        fn long_files_are_not_read_to_the_end() {
            let root = Root::new("long-limit", "0::/\n");
            let limit = format!("{}7\n", "0".repeat(62));
            root.write("sys/fs/cgroup/memory.max", &limit);
            assert_eq!(memory_limit(&root.0), Some(7));
            root.write("sys/fs/cgroup/memory.max", format!("0{limit}"));
            assert_eq!(memory_limit(&root.0), None);

            let root = Root::new("long-path", format!("0::/{}\n", "a/".repeat(2046)));
            root.write("sys/fs/cgroup/memory.max", "7\n");
            assert_eq!(memory_limit(&root.0), None);
            root.write("proc/self/cgroup", format!("0::/{}\n", "a/".repeat(2045)));
            assert_eq!(memory_limit(&root.0), Some(7));
        }

        #[test]
        fn a_system_without_cgroups_has_no_limit() {
            assert_eq!(memory_limit(Path::new("/does/not/exist")), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{cpu_threads, total_memory};

    #[test]
    fn the_hardware_of_this_computer_is_known() {
        assert!(cpu_threads().unwrap() > 0);
        let memory = total_memory().unwrap();
        assert!((1 << 24..1 << 50).contains(&memory), "{memory}");
    }
}
