use std::fs::{self, DirBuilder, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};

pub fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let info = fs::symlink_metadata(path)?;
    ensure!(
        info.is_dir(),
        "state path isn't a directory: {}",
        path.display()
    );
    let owner = rustix::process::geteuid().as_raw();
    ensure!(
        info.uid() == owner,
        "state directory is not owned by the current user: {}",
        path.display()
    );
    ensure!(
        info.permissions().mode() & 0o077 == 0,
        "state directory needs mode 0700: {}",
        path.display()
    );

    // A private leaf is not enough if an untrusted user can rename it through
    // a writable parent. Permit shared sticky directories such as /tmp only
    // when they are owned by root or this user.
    let canonical = path.canonicalize()?;
    for parent in canonical.ancestors().skip(1) {
        let metadata = fs::metadata(parent)?;
        ensure!(metadata.is_dir(), "state parent isn't a directory");
        let mode = metadata.permissions().mode();
        let parent_owner = metadata.uid();
        ensure!(
            parent_owner == 0 || parent_owner == owner,
            "state directory has a parent owned by another user: {}",
            parent.display()
        );
        if mode & 0o022 != 0 {
            ensure!(
                mode & 0o1000 != 0 && (parent_owner == 0 || parent_owner == owner),
                "state directory has an unprotected writable parent: {}",
                parent.display()
            );
        }
    }
    Ok(())
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    use rustix::fs::{OFlags, open};

    let descriptor = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)
    .with_context(|| format!("open {}", path.display()))?;
    let file = File::from(descriptor);
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "state record isn't a regular file: {}",
        path.display()
    );
    serde_json::from_reader(file).with_context(|| format!("decode {}", path.display()))
}

pub fn write<T: Serialize + ?Sized>(path: &Path, value: &T, create: bool) -> Result<()> {
    let dir = path.parent().context("state record needs a directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_data()?;
    if create {
        temp.persist_noclobber(path)?;
    } else {
        temp.persist(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dirs_reject_writable_unprotected_parents() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(private_dir(&shared.join("state")).is_err());
    }

    #[test]
    fn private_dirs_accept_trusted_sticky_parent_and_keep_leaf_private() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("sticky");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
        let state = shared.join("state");
        private_dir(&state).unwrap();
        assert_eq!(
            fs::metadata(state).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn read_rejects_final_symlink_without_following_it() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target.json");
        let link = temp.path().join("link.json");
        fs::write(&target, br#"{"safe":true}"#).unwrap();
        symlink(&target, &link).unwrap();
        assert!(read::<serde_json::Value>(&link).is_err());
        assert_eq!(read::<serde_json::Value>(&target).unwrap()["safe"], true);
    }
}
