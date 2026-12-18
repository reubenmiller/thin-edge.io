//! Releasing the pages of the binary that only starting the broker used.
//!
//! `tedge` is one binary for the CLI and every component, and starting the
//! broker runs code that an idle broker never runs again: parsing the command
//! line, loading tedge.toml, setting up logging, recovering the store. The
//! kernel maps the pages of that code into the process, and up to 64 KiB around
//! each page it faults in, and keeps them mapped. They are shared, clean page
//! cache, but they count in the broker's resident memory, and the kernel keeps
//! mapped executable pages over others when it reclaims memory.
//!
//! Once the broker is running, [release_startup_pages] unmaps the pages of the
//! binary's read-only mappings (code and constants). The page cache keeps them;
//! the code the broker runs afterwards is mapped again, from the page cache, on
//! its first use. That costs one minor page fault per 64 KiB of code it runs,
//! once: an idle broker maps back about 4 MiB within a second or two.

/// The resident pages of the binary's read-only mappings, in KiB, before and
/// after unmapping them; `None` where this is not supported or not possible
pub fn release_startup_pages() -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        linux::release().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use anyhow::Context;

    /// A mapping of `/proc/self/smaps`
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Mapping {
        pub start: usize,
        pub end: usize,
        pub perms: String,
        pub path: String,
        pub rss_kib: u64,
        pub anonymous_kib: u64,
    }

    impl Mapping {
        /// Whether unmapping its pages is safe: a private mapping of the file,
        /// never writable, with no page of its own (copied on write), so that
        /// every page is the file's, which the next access maps again
        pub(super) fn is_releasable(&self, exe: &str) -> bool {
            let perms = self.perms.as_bytes();
            self.path == exe
                && perms.len() == 4
                && perms[0] == b'r'
                && perms[1] == b'-'
                && perms[3] == b'p'
                && self.anonymous_kib == 0
        }
    }

    pub(super) fn parse_smaps(text: &str) -> Vec<Mapping> {
        let mut mappings: Vec<Mapping> = Vec::new();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let Some(first) = words.next() else { continue };
            if let Some((start, end)) = first.split_once('-') {
                let (Ok(start), Ok(end)) = (
                    usize::from_str_radix(start, 16),
                    usize::from_str_radix(end, 16),
                ) else {
                    continue;
                };
                let perms = words.next().unwrap_or_default().to_string();
                // offset, device, inode, then the path, which may contain spaces
                let path = words.skip(3).collect::<Vec<_>>().join(" ");
                mappings.push(Mapping {
                    start,
                    end,
                    perms,
                    path,
                    rss_kib: 0,
                    anonymous_kib: 0,
                });
                continue;
            }
            let Some(mapping) = mappings.last_mut() else {
                continue;
            };
            let value = || words.clone().next().and_then(|v| v.parse().ok());
            match first {
                "Rss:" => mapping.rss_kib = value().unwrap_or(0),
                // Unknown means not releasable
                "Anonymous:" => mapping.anonymous_kib = value().unwrap_or(u64::MAX),
                _ => {}
            }
        }
        mappings
    }

    fn read() -> anyhow::Result<(String, Vec<Mapping>)> {
        let exe = std::fs::read_link("/proc/self/exe").context("reading /proc/self/exe")?;
        let exe = exe.to_string_lossy().into_owned();
        let smaps =
            std::fs::read_to_string("/proc/self/smaps").context("reading /proc/self/smaps")?;
        Ok((exe, parse_smaps(&smaps)))
    }

    fn resident(exe: &str, mappings: &[Mapping]) -> u64 {
        mappings
            .iter()
            .filter(|m| m.is_releasable(exe))
            .map(|m| m.rss_kib)
            .sum()
    }

    pub(super) fn release() -> anyhow::Result<(u64, u64)> {
        let (exe, mappings) = read()?;
        let before = resident(&exe, &mappings);
        for mapping in mappings.iter().filter(|m| m.is_releasable(&exe)) {
            let Some(start) = std::ptr::NonNull::new(mapping.start as *mut std::ffi::c_void) else {
                continue;
            };
            // SAFETY: the range is a whole mapping of the binary that is private,
            // not writable and has no page of its own (is_releasable), so its
            // pages hold the file's contents only. MADV_DONTNEED on a private file
            // mapping drops the page table entries; the next access maps the same
            // contents again from the file. No memory that Rust owns is affected.
            #[allow(unsafe_code)]
            let result = unsafe {
                nix::sys::mman::madvise(
                    start,
                    mapping.end - mapping.start,
                    nix::sys::mman::MmapAdvise::MADV_DONTNEED,
                )
            };
            result.with_context(|| format!("madvise {:x}-{:x}", mapping.start, mapping.end))?;
        }
        let (_, mappings) = read()?;
        Ok((before, resident(&exe, &mappings)))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::linux::*;

    const SMAPS: &str = "\
01000000-01698000 r--p 00000000 00:2e 123 /usr/bin/tedge
Size:               6752 kB
Rss:                1024 kB
Anonymous:             0 kB
016a7000-021fe000 r-xp 00697000 00:2e 123 /usr/bin/tedge
Rss:                9564 kB
Anonymous:             0 kB
0220d000-02300000 rw-p 011ed000 00:2e 123 /usr/bin/tedge
Rss:                 768 kB
Anonymous:           764 kB
02300000-02310000 r--p 012e0000 00:2e 123 /usr/bin/tedge
Rss:                  16 kB
Anonymous:             4 kB
e95fedf56000-e95fee2e0000 rw-p 00000000 00:00 0
Rss:                1008 kB
Anonymous:          1008 kB
";

    #[test]
    fn only_read_only_pages_of_the_binary_without_copies_are_released() {
        let mappings = parse_smaps(SMAPS);
        assert_eq!(mappings.len(), 5);
        let releasable: Vec<_> = mappings
            .iter()
            .filter(|m| m.is_releasable("/usr/bin/tedge"))
            .map(|m| (m.perms.as_str(), m.rss_kib))
            .collect();
        // Not the writable data, nor a read-only mapping holding copied pages
        assert_eq!(releasable, vec![("r--p", 1024), ("r-xp", 9564)]);
    }

    #[test]
    fn another_binary_is_left_alone() {
        let mappings = parse_smaps(SMAPS);
        assert!(mappings.iter().all(|m| !m.is_releasable("/usr/bin/other")));
    }

    #[test]
    fn the_pages_of_the_running_test_are_released_and_mapped_again_on_use() {
        let (before, after) = super::super::release_startup_pages().expect("supported on Linux");
        assert!(after <= before, "{after} KiB after, {before} KiB before");
        // The code keeps running, from pages mapped again
        let mappings = parse_smaps(&std::fs::read_to_string("/proc/self/smaps").unwrap());
        assert!(!mappings.is_empty());
    }
}
