use std::fs::{self, DirBuilder, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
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
    ensure!(
        info.permissions().mode() & 0o077 == 0,
        "state directory needs mode 0700: {}",
        path.display()
    );
    Ok(())
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("open {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "state record isn't a regular file: {}",
        path.display()
    );
    serde_json::from_reader(File::open(path)?).with_context(|| format!("decode {}", path.display()))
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
