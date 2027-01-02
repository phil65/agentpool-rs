use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes};
use std::os::windows::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};

use super::{Info, Type};

pub(super) type Timestamp = std::time::SystemTime;

pub(super) struct Dir(PathBuf);

const REPARSE_POINT: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x00200000;
const BACKUP_SEMANTICS: u32 = 0x02000000;
const WRITE_ATTRIBUTES: u32 = 0x100;

impl Dir {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
            "expected a directory"
        );
        Ok(Self(path.to_owned()))
    }

    pub(super) fn child(&self, name: &OsStr) -> Result<Self> {
        Self::open(&self.0.join(name))
    }

    pub(super) fn names(&self) -> Result<Vec<OsString>> {
        Ok(fs::read_dir(&self.0)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<_>>()?)
    }

    pub(super) fn info(&self, name: &OsStr) -> Result<Info> {
        let meta = self.0.join(name).symlink_metadata()?;
        let kind = if meta.is_symlink() {
            Type::Link {
                directory: meta.file_type().is_symlink_dir(),
            }
        } else if meta.file_attributes() & REPARSE_POINT != 0 {
            Type::Special
        } else if meta.is_dir() {
            Type::Directory
        } else {
            Type::File
        };
        Ok(Info {
            kind,
            size: meta.len(),
            mode: u32::from(meta.permissions().readonly()),
            modified: meta.modified()?,
            shared: kind == Type::File,
        })
    }

    pub(super) fn target(&self, name: &OsStr) -> Result<OsString> {
        Ok(fs::read_link(self.0.join(name))?.into_os_string())
    }

    pub(super) fn read(&self, name: &OsStr) -> Result<File> {
        Ok(File::options()
            .read(true)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(self.0.join(name))?)
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> Result<()> {
        Ok(fs::create_dir(self.0.join(name))?)
    }

    pub(super) fn link(&self, name: &OsStr, target: &OsStr, directory: bool) -> Result<()> {
        let path = self.0.join(name);
        if directory {
            std::os::windows::fs::symlink_dir(target, path)?;
        } else {
            std::os::windows::fs::symlink_file(target, path)?;
        }
        Ok(())
    }

    pub(super) fn create(&self, name: &OsStr) -> Result<File> {
        Ok(File::create_new(self.0.join(name))?)
    }

    pub(super) fn unlink(&self, name: &OsStr, kind: Type) -> Result<()> {
        let path = self.0.join(name);
        if matches!(kind, Type::Directory | Type::Link { directory: true }) {
            fs::remove_dir(path)?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub(super) fn set_mode(&self, name: &OsStr, mode: u32) -> Result<()> {
        let path = self.0.join(name);
        let mut permissions = path.symlink_metadata()?.permissions();
        permissions.set_readonly(mode != 0);
        Ok(fs::set_permissions(path, permissions)?)
    }

    pub(super) fn set_time(&self, name: &OsStr, time: Timestamp) -> Result<()> {
        let file = File::options()
            .access_mode(WRITE_ATTRIBUTES)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(self.0.join(name))?;
        Ok(file.set_times(FileTimes::new().set_modified(time))?)
    }
}
