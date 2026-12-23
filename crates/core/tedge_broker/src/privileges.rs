//! Running as the user and group of system.toml
//!
//! As mosquitto does with its `user` setting, tedge-broker started as root (as
//! tedge-broker.service does) switches to the user and group that own
//! thin-edge.io's files, `user` and `group` in system.toml (by default tedge),
//! before it opens anything. So a device with a custom user needs no systemd
//! override for the broker. Started as any other user (a systemd override of
//! `User=`, `tedge run all`, a developer), it stays that user.

use anyhow::bail;
use anyhow::Context;
use camino::Utf8Path;
use nix::unistd::Gid;
use nix::unistd::Group;
use nix::unistd::Uid;
use nix::unistd::User;
use tedge_config::SystemConfig;

/// The user and group the broker switched to
#[derive(Debug, PartialEq, Eq)]
pub struct SwitchedTo {
    pub user: String,
    pub group: String,
}

/// Switches to the user and group of system.toml if running as root. Creates
/// `runtime_dir` for the user first, as only root can in /run; the broker runs
/// without it if that fails.
pub fn switch_to_system_user(
    config_dir: &Utf8Path,
    runtime_dir: &Utf8Path,
) -> anyhow::Result<Option<SwitchedTo>> {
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
    give_runtime_dir(runtime_dir, uid, gid);
    switch(&system.user, uid, gid)?;
    Ok(Some(SwitchedTo {
        user: system.user,
        group: system.group,
    }))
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

fn give_runtime_dir(dir: &Utf8Path, uid: Uid, gid: Gid) {
    // Only if /run exists, and never through a link to another place
    let _ = std::fs::create_dir(dir);
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        let _ = nix::unistd::chown(dir.as_std_path(), Some(uid), Some(gid));
    }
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
            switch_to_system_user(dir, "/nonexistent/tedge-broker".into()).unwrap(),
            None
        );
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
