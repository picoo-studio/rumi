use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) enum Kind {
    ConfigMigration,
    CorruptHistory,
}

pub(crate) struct Batch(PathBuf);

impl Batch {
    pub(crate) fn new(data: &Path, kind: Kind) -> io::Result<Self> {
        let log = data.join("log");
        match fs::create_dir(&log) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&log)?.is_dir() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        let root = log.join("backups");
        let category = root.join(match kind {
            Kind::ConfigMigration => "config-migrate",
            Kind::CorruptHistory => "history-corrupt",
        });
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for dir in [&root, &category] {
            match builder.create(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(dir)?;
                    if !meta.is_dir() {
                        return Err(error);
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if meta.permissions().mode() & 0o077 != 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("备份目录 {} 必须仅当前用户可访问", dir.display()),
                            ));
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let dir = category.join(format!(
            "{}-{}",
            rumi_core::protocol::nid(),
            std::process::id()
        ));
        builder.create(&dir)?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn save(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.0.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            return match fs::remove_file(&path) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::new(
                    error.kind(),
                    format!("{error}；删除不完整备份 {} 失败：{cleanup}", path.display()),
                )),
            };
        }
        Ok(())
    }
}
