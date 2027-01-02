//! Resolve one name at a time relative to an open directory. In particular
//! neither a stale directory listing nor a replaced ancestor can turn an
//! operation on a child into an operation through a symlink.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use anyhow::{Result, ensure};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Timespec, Timestamps};

use super::{Info, Type};

pub(super) type Timestamp = (i64, u32);

/// Sample the filesystem clock, which can lag behind SystemTime::now().
pub(super) fn clock(path: &Path) -> Result<(u64, Timestamp)> {
    let meta = tempfile::tempfile_in(path)?.metadata()?;
    Ok((meta.dev(), (meta.mtime(), meta.mtime_nsec() as u32)))
}

pub(super) struct Dir(File);

fn flags() -> OFlags {
    OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK
}

impl Dir {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Ok(Self(
            fs::open(path, flags() | OFlags::DIRECTORY, Mode::empty())?.into(),
        ))
    }

    pub(super) fn child(&self, name: &OsStr) -> Result<Self> {
        Ok(Self(
            fs::openat(&self.0, name, flags() | OFlags::DIRECTORY, Mode::empty())?.into(),
        ))
    }

    pub(super) fn names(&self) -> Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&self.0)? {
            let entry = entry?;
            let bytes = entry.file_name().to_bytes();
            if bytes != b"." && bytes != b".." {
                names.push(OsString::from_vec(bytes.to_vec()));
            }
        }
        Ok(names)
    }

    #[allow(clippy::unnecessary_cast)] // stat fields have different widths on Darwin and Linux.
    pub(super) fn info(&self, name: &OsStr) -> Result<Info> {
        let stat = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Type::Directory,
            FileType::RegularFile => Type::File,
            FileType::Symlink => Type::Link { directory: false },
            _ => Type::Special,
        };
        Ok(Info {
            kind,
            mode: stat.st_mode as u32 & 0o7777,
            size: stat.st_size as u64,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as u32),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as u32),
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            shared: kind != Type::Directory && stat.st_nlink > 1,
        })
    }

    pub(super) fn target(&self, name: &OsStr) -> Result<OsString> {
        Ok(OsString::from_vec(
            fs::readlinkat(&self.0, name, Vec::new())?.into_bytes(),
        ))
    }

    pub(super) fn read(&self, name: &OsStr) -> Result<File> {
        let file = File::from(fs::openat(
            &self.0,
            name,
            flags() | OFlags::RDONLY,
            Mode::empty(),
        )?);
        ensure!(file.metadata()?.is_file(), "expected a regular file");
        Ok(file)
    }

    // A read-only directory can contain changed files. Only grant owner
    // write access for an operation that needs it, then put the mode back.
    fn change<T>(&self, op: impl Fn() -> rustix::io::Result<T>) -> Result<T> {
        match op() {
            Err(rustix::io::Errno::ACCESS) => {
                let old = self.0.metadata()?.permissions();
                self.0
                    .set_permissions(Permissions::from_mode(old.mode() | 0o200))?;
                let result = op();
                self.0.set_permissions(old)?;
                Ok(result?)
            }
            result => Ok(result?),
        }
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> Result<()> {
        self.change(|| fs::mkdirat(&self.0, name, Mode::RWXU))
    }

    pub(super) fn link(&self, name: &OsStr, target: &OsStr, _: bool) -> Result<()> {
        self.change(|| fs::symlinkat(target, &self.0, name))
    }

    pub(super) fn create(&self, name: &OsStr) -> Result<File> {
        Ok(self
            .change(|| {
                fs::openat(
                    &self.0,
                    name,
                    flags() | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
                    Mode::RUSR | Mode::WUSR,
                )
            })?
            .into())
    }

    pub(super) fn unlink(&self, name: &OsStr, kind: Type) -> Result<()> {
        let flags = if kind == Type::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        self.change(|| fs::unlinkat(&self.0, name, flags))
    }

    pub(super) fn set_mode(&self, name: &OsStr, mode: u32) -> Result<()> {
        let file = File::from(fs::openat(
            &self.0,
            name,
            flags() | OFlags::RDONLY,
            Mode::empty(),
        )?);
        file.set_permissions(Permissions::from_mode(mode))?;
        Ok(())
    }

    pub(super) fn set_time(&self, name: &OsStr, (sec, ns): Timestamp) -> Result<()> {
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: fs::UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: sec,
                tv_nsec: ns.into(),
            },
        };
        fs::utimensat(&self.0, name, &times, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(())
    }
}
