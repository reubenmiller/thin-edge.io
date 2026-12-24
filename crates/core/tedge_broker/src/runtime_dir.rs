//! The RAM-backed directory for records that need not reach the disk yet
//!
//! See [crate::mqtt] and its journal: what is only written there survives a
//! crash of the broker, but not a power cut, and does not wear out the flash.

use anyhow::bail;
use anyhow::Context;
use camino::Utf8Path;
use camino::Utf8PathBuf;

/// Names the store in a state directory, so that records left in RAM are never
/// read into another one
const STORE_ID: &str = "store_id";

/// The directory in `runtime` for the store in `state`, created if needed.
/// Fails unless `runtime` is in RAM: elsewhere, it would only add writes.
///
/// The standalone broker and the one in `tedge run all` have a directory each,
/// for the same store. Messages a crash left in the other one are moved here,
/// so that they are neither lost now nor read again after newer ones.
pub(crate) fn open(runtime: &Utf8Path, state: &Utf8Path) -> anyhow::Result<Utf8PathBuf> {
    create_private(runtime)?;
    if !is_ram_backed(runtime) {
        bail!("{runtime} is not in RAM (tmpfs)");
    }
    let id = store_id(state)?;
    let dir = runtime.join(&id);
    let other = match runtime.file_name() {
        Some("tedge-broker") => Some("tedge-run-broker"),
        Some("tedge-run-broker") => Some("tedge-broker"),
        _ => None,
    };
    if let Some(other) = other {
        // Fails when there are none, as after a clean stop under systemd
        let _ = std::fs::rename(runtime.with_file_name(other).join(&id), &dir);
    }
    create_private(&dir)?;
    Ok(dir)
}

pub(crate) fn store_id(state: &Utf8Path) -> anyhow::Result<String> {
    let path = state.join(STORE_ID);
    if let Ok(id) = std::fs::read_to_string(&path) {
        if id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(id);
        }
    }
    let id = format!("{:016x}", fastrand::u64(..));
    crate::files::write_atomically(&path, id.as_bytes())
        .with_context(|| format!("writing {path}"))?;
    Ok(id)
}

/// Creates a directory that only the broker's user can read: it holds messages
fn create_private(dir: &Utf8Path) -> anyhow::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("creating {dir}"))
}

#[cfg(target_os = "linux")]
fn is_ram_backed(dir: &Utf8Path) -> bool {
    use nix::sys::statfs;
    // RAMFS_MAGIC is not in nix
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    statfs::statfs(dir.as_std_path()).is_ok_and(|fs| {
        let kind = fs.filesystem_type();
        kind == statfs::TMPFS_MAGIC || (kind.0 as i64 & 0xffff_ffff) == RAMFS_MAGIC
    })
}

/// Other systems have no directory in RAM to rely on
#[cfg(not(target_os = "linux"))]
fn is_ram_backed(_dir: &Utf8Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_keeps_its_id_and_differs_from_others() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        for name in ["a", "b"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        let id = store_id(&dir.join("a")).unwrap();
        assert_eq!(store_id(&dir.join("a")).unwrap(), id);
        assert_ne!(store_id(&dir.join("b")).unwrap(), id);
        // Never a path out of the runtime directory
        std::fs::write(dir.join("a").join(STORE_ID), "../../etc").unwrap();
        assert_eq!(store_id(&dir.join("a")).unwrap().len(), 16);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn messages_left_by_the_other_service_are_taken_over() {
        let state = tempfile::tempdir().unwrap();
        let state = Utf8Path::from_path(state.path()).unwrap();
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let shm = Utf8Path::from_path(shm.path()).unwrap();
        let standalone = open(&shm.join("tedge-broker"), state).unwrap();
        std::fs::write(standalone.join("1.seg"), "messages").unwrap();
        let embedded = open(&shm.join("tedge-run-broker"), state).unwrap();
        assert!(embedded.join("1.seg").exists());
        assert!(!standalone.exists());
        let standalone = open(&shm.join("tedge-broker"), state).unwrap();
        assert!(standalone.join("1.seg").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_directory_in_ram_is_used() {
        let state = tempfile::tempdir().unwrap();
        let state = Utf8Path::from_path(state.path()).unwrap();
        if let Ok(shm) = tempfile::tempdir_in("/dev/shm") {
            let shm = Utf8Path::from_path(shm.path()).unwrap();
            assert!(open(shm, state).unwrap().is_dir());
        }
        // The directory of the package's sources, which is on a disk
        let disk = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"));
        if let Ok(disk) = disk {
            let disk = Utf8Path::from_path(disk.path()).unwrap();
            assert!(open(disk, state).is_err());
        }
    }
}
