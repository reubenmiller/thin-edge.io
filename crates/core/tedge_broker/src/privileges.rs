//! Running as the user and group of system.toml
//!
//! As mosquitto does with its `user` setting, tedge-broker started as root (as
//! tedge-broker.service does) switches to the user and group that own
//! thin-edge.io's files, `user` and `group` in system.toml (by default tedge),
//! before it opens anything. So a device with a custom user needs no systemd
//! override for the broker. Started as any other user (a systemd override of
//! `User=`, `tedge run all`, a developer), it stays that user.

use crate::state_dir::FORMAT_FILE;
use crate::state_dir::LOCK_FILE;
use anyhow::bail;
use anyhow::Context;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use nix::dir::Dir;
use nix::fcntl::openat;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::unistd::fchown;
use nix::unistd::Gid;
use nix::unistd::Group;
use nix::unistd::Uid;
use nix::unistd::User;
use std::fs::File;
use std::fs::Metadata;
use std::fs::TryLockError;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use tedge_config::SystemConfig;

/// The user and group the broker switched to
#[derive(Debug, PartialEq, Eq)]
pub struct SwitchedTo {
    pub user: String,
    pub group: String,
}

/// Directories that could not be given to the user, with the reason
pub type NotGiven = Vec<(Utf8PathBuf, std::io::Error)>;

/// Switches to the user and group of system.toml if running as root. First gives
/// `runtime_dir` to the user, creating it if needed, as only root can in /run, and
/// `state_dir`. The broker is started even if that fails.
pub fn switch_to_system_user(
    config_dir: &Utf8Path,
    runtime_dir: &Utf8Path,
    state_dir: Option<&Utf8Path>,
) -> anyhow::Result<Option<(SwitchedTo, NotGiven)>> {
    if !Uid::effective().is_root() {
        return Ok(None);
    }
    let system = SystemConfig::try_new(config_dir)
        .with_context(|| format!("reading the user and group in {config_dir}/system.toml"))?;
    let (uid, gid) = resolve(&system.user, &system.group)?;
    // Root, a user of system.toml, keeps root
    if uid.is_root() {
        return Ok(None);
    }
    let mut not_given = Vec::new();
    if let Err(e) = give_runtime_dir(runtime_dir, uid, gid) {
        not_given.push((runtime_dir.to_owned(), e));
    }
    if let Some((dir, Err(e))) = state_dir.map(|dir| (dir, give_state_dir(dir, uid, gid))) {
        not_given.push((dir.to_owned(), e));
    }
    switch(&system.user, uid, gid)?;
    let to = SwitchedTo {
        user: system.user,
        group: system.group,
    };
    Ok(Some((to, not_given)))
}

fn resolve(user: &str, group: &str) -> anyhow::Result<(Uid, Gid)> {
    let uid = User::from_name(user)
        .with_context(|| format!("looking up the user {user:?} of system.toml"))?
        .with_context(|| {
            format!("the user {user:?} does not exist (system.toml `user`, by default tedge)")
        })?
        .uid;
    let gid = Group::from_name(group)
        .with_context(|| format!("looking up the group {group:?} of system.toml"))?
        .with_context(|| {
            format!("the group {group:?} does not exist (system.toml `group`, by default tedge)")
        })?
        .gid;
    Ok((uid, gid))
}

/// Gives the directory and what is in it to the user. After a crash it holds the
/// messages that are not on the disk yet, and systemd gives a unit's runtime
/// directory, contents included, to the unit's user on each start: root here.
fn give_runtime_dir(dir: &Utf8Path, uid: Uid, gid: Gid) -> std::io::Result<()> {
    // Only if /run exists, and never through a link to another place
    let _ = std::fs::create_dir(dir);
    let top = open_nofollow(nix::fcntl::AT_FDCWD, dir.as_std_path(), OFlag::O_DIRECTORY)?;
    let meta = top.metadata()?;
    // Given last, so all of it is the user's already
    if (meta.uid(), meta.gid()) == (uid.as_raw(), gid.as_raw()) {
        return Ok(());
    }
    give_tree(top, &meta, uid, gid, 0)
}

/// Gives the state directory to the user if another one had it: that of
/// system.toml before it was changed, or of a systemd unit with `User=`. The files
/// are private, so the broker could not even start.
fn give_state_dir(dir: &Utf8Path, uid: Uid, gid: Gid) -> std::io::Result<()> {
    let is_given = |meta: &Metadata| (meta.uid(), meta.gid()) == (uid.as_raw(), gid.as_raw());
    match std::fs::metadata(dir) {
        Ok(meta) if !is_given(&meta) => {}
        _ => return Ok(()),
    }
    let top = open_nofollow(nix::fcntl::AT_FDCWD, dir.as_std_path(), OFlag::O_DIRECTORY)?;
    let meta = top.metadata()?;
    // The user may be able to change tedge.toml, where the path is from, but must
    // not get any other directory by that
    if is_given(&meta) || open_nofollow(&top, FORMAT_FILE, OFlag::empty()).is_err() {
        return Ok(());
    }
    // Held until all is given
    let lock = open_nofollow(&top, LOCK_FILE, OFlag::empty());
    if let Ok(Err(TryLockError::WouldBlock)) = lock.as_ref().map(File::try_lock) {
        // This broker will not start, and the running one needs its files
        return Ok(());
    }
    give_tree(top, &meta, uid, gid, 0)
}

/// Gives what is in a directory to the user, then the directory. The user may
/// not be trusted: only what was opened here, without following links, is given,
/// if it has the owner and file system of `top`, and no other name elsewhere.
fn give_tree(dir: File, top: &Metadata, uid: Uid, gid: Gid, depth: usize) -> std::io::Result<()> {
    // The store's own directories are 3 deep
    if depth > 8 {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    for entry in Dir::from_fd(dir.try_clone()?.into())?.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        // A link, or gone
        let Ok(file) = open_nofollow(&dir, name, OFlag::empty()) else {
            continue;
        };
        let meta = file.metadata()?;
        if (meta.dev(), meta.uid()) != (top.dev(), top.uid()) {
            continue;
        }
        if meta.is_dir() {
            give_tree(file, top, uid, gid, depth + 1)?;
        } else if meta.is_file() && meta.nlink() == 1 {
            fchown(&file, Some(uid), Some(gid))?;
        }
    }
    Ok(fchown(&dir, Some(uid), Some(gid))?)
}

fn open_nofollow<P: ?Sized + nix::NixPath>(
    dir: impl AsFd,
    path: &P,
    flags: OFlag,
) -> std::io::Result<File> {
    // Without waiting for the other end of a FIFO
    let flags = flags | OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    Ok(openat(dir, path, flags, Mode::empty())?.into())
}

fn switch(user: &str, uid: Uid, gid: Gid) -> anyhow::Result<()> {
    // The groups first, while still root: the user's supplementary groups
    // replace root's, then the primary group
    set_groups(user, gid)?;
    nix::unistd::setgid(gid).with_context(|| format!("switching to the group {gid}"))?;
    nix::unistd::setuid(uid).with_context(|| format!("switching to the user {user:?}"))?;
    if nix::unistd::setuid(Uid::from_raw(0)).is_ok() {
        bail!("switched to the user {user:?}, but could still switch back to root");
    }
    Ok(())
}

#[cfg(not(target_vendor = "apple"))]
fn set_groups(user: &str, gid: Gid) -> anyhow::Result<()> {
    let name = std::ffi::CString::new(user).context("the user name has a NUL byte")?;
    nix::unistd::initgroups(&name, gid)
        .with_context(|| format!("setting the supplementary groups of the user {user:?}"))
}

#[cfg(target_vendor = "apple")]
fn set_groups(_user: &str, _gid: Gid) -> anyhow::Result<()> {
    bail!("switching users is not supported on this system: start tedge-broker as the user it should run as")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_the_same_user_unless_root() {
        if Uid::effective().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        std::fs::write(dir.join("system.toml"), "user = \"nobody\"\n").unwrap();
        assert_eq!(
            switch_to_system_user(dir, "/nonexistent/tedge-broker".into(), None)
                .unwrap()
                .map(|(to, _)| to),
            None
        );
    }

    /// Another owner that this user may give its files to: any, as root, or else
    /// one of its other groups
    fn another_owner() -> Option<(Uid, Gid)> {
        if Uid::effective().is_root() {
            return Some((Uid::from_raw(12345), Gid::from_raw(12345)));
        }
        let groups = std::process::Command::new("id").arg("-G").output().ok()?;
        let groups = String::from_utf8(groups.stdout).ok()?;
        let dir = tempfile::tempdir().unwrap();
        let current = std::fs::metadata(dir.path()).unwrap().gid();
        let other = groups
            .split_whitespace()
            .filter_map(|gid| gid.parse().ok())
            .find(|gid| *gid != current && *gid != Gid::effective().as_raw())?;
        Some((Uid::effective(), Gid::from_raw(other)))
    }

    #[test]
    fn the_runtime_directory_is_given_with_what_a_crash_left_in_it() {
        let Some((uid, gid)) = another_owner() else {
            eprintln!("skipped: this user has a single group");
            return;
        };
        let owned = |path: &Utf8Path| {
            let meta = std::fs::symlink_metadata(path).unwrap();
            (meta.uid(), meta.gid()) == (uid.as_raw(), gid.as_raw())
        };
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let runtime = dir.join("tedge-broker");
        let queue = runtime.join("0123456789abcdef/queue");
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::write(queue.join("1.seg"), "messages").unwrap();
        // What a malicious user may have left in it, to be given other files
        let outside = dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        for file in ["linked", "hard"] {
            std::fs::write(outside.join(file), "root's").unwrap();
        }
        std::os::unix::fs::symlink(&outside, runtime.join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("linked"), queue.join("file")).unwrap();
        std::fs::hard_link(outside.join("hard"), queue.join("hard")).unwrap();
        nix::unistd::mkfifo(queue.join("fifo").as_std_path(), Mode::S_IRWXU).unwrap();

        give_runtime_dir(&runtime, uid, gid).unwrap();

        for given in [&runtime, &queue, &queue.join("1.seg")] {
            assert!(owned(given), "{given}");
        }
        for other in [&outside, &outside.join("linked"), &outside.join("hard")] {
            assert!(!owned(other), "{other}");
        }
        // Already the user's: nothing to go through (on macOS, a new file has the
        // group of its directory anyway)
        std::fs::write(queue.join("2.seg"), "more").unwrap();
        give_runtime_dir(&runtime, uid, gid).unwrap();
        assert!(!owned(&queue.join("2.seg")) || cfg!(target_vendor = "apple"));

        // Never through a link
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        assert!(give_runtime_dir(&dir.join("link"), uid, gid).is_err());
        assert!(!owned(&outside));
    }

    #[test]
    fn the_state_of_the_previous_user_is_given() {
        let Some((uid, gid)) = another_owner() else {
            eprintln!("skipped: this user has a single group");
            return;
        };
        let owned = |path: &Utf8Path| {
            let meta = std::fs::symlink_metadata(path).unwrap();
            (meta.uid(), meta.gid()) == (uid.as_raw(), gid.as_raw())
        };
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let state = dir.join("broker");
        // Nothing yet: the broker creates it
        give_state_dir(&state, uid, gid).unwrap();
        assert!(!state.exists());

        // Not the state of a broker, whatever tedge.toml says
        std::fs::create_dir_all(state.join("mqtt-queue")).unwrap();
        std::fs::write(state.join("mqtt-queue/1.seg"), "messages").unwrap();
        give_state_dir(&state, uid, gid).unwrap();
        assert!(!owned(&state) && !owned(&state.join("mqtt-queue/1.seg")));

        // In use by another broker, as the previous user
        let running = crate::state_dir::open(&state).unwrap();
        give_state_dir(&state, uid, gid).unwrap();
        assert!(!owned(&state));
        drop(running);

        give_state_dir(&state, uid, gid).unwrap();
        for given in ["", "format", "lock", "mqtt-queue", "mqtt-queue/1.seg"] {
            assert!(owned(&state.join(given)), "{given}");
        }
    }

    #[test]
    fn names_a_missing_user_or_group() {
        let err = resolve("tedge-no-such-user", "root").unwrap_err();
        assert!(format!("{err:#}")
            .contains("\"tedge-no-such-user\" does not exist (system.toml `user`"));
        let root = User::from_uid(Uid::from_raw(0)).unwrap().unwrap().name;
        let err = resolve(&root, "tedge-no-such-group").unwrap_err();
        assert!(format!("{err:#}")
            .contains("\"tedge-no-such-group\" does not exist (system.toml `group`"));
    }
}
