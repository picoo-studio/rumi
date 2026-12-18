//! 单次查找的硬边界：拒绝过宽的根、跳过构建缓存、到点就停。
//!
//! rig-tools 的 walk 只按名字跳过 `target` 与隐藏目录，家目录或数据目录里的
//! `cargo-target`、`node_modules` 这类缓存照样整棵扫完（实测单次 30–103 秒）。
//! 这里包一层 [`Workspace`]，在列文件与读文件两步都把范围和耗时限死。

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ignore::overrides::OverrideBuilder;
use ignore::WalkBuilder;
use rig_tools::process::{Launcher, Process, Spawn};
use rig_tools::workspace::{Contents, Listed, Listing, Observation, Stat, Workspace};

use super::is_noise_dir_name;

/// 单次查找的时间上限。到点即失败，不留后台线程继续扫。
pub(super) const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) const TIMEOUT_HINT: &str =
    "查找超时：范围太大。请把 path 指到更具体的目录，或用 glob 限定后重试；不要原样重试。";

/// 根目录是否过宽：文件系统根、家目录、数据目录，以及它们的祖先。
///
/// `home`/`data` 为 `None` 时该侧不参与判定。
pub(super) fn too_broad(root: &Path, home: Option<&Path>, data: Option<&Path>) -> bool {
    root.parent().is_none()
        || home.is_some_and(|home| home.starts_with(root))
        || data.is_some_and(|data| data.starts_with(root))
}

/// 限时、跳过构建缓存的工作区；其余行为原样转给内层。
#[derive(Debug)]
pub(super) struct Bounded {
    inner: Arc<dyn Workspace>,
    deadline: Instant,
}

impl Bounded {
    pub(super) fn new(inner: Arc<dyn Workspace>, timeout: Duration) -> Self {
        Self {
            inner,
            deadline: Instant::now() + timeout,
        }
    }

    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

impl Workspace for Bounded {
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }

    fn host_for(&self, path: &Path) -> Option<&str> {
        self.inner.host_for(path)
    }

    fn stat(&self, path: &Path) -> io::Result<Stat> {
        self.inner.stat(path)
    }

    fn read(&self, path: &Path, limit: u64) -> io::Result<Contents> {
        self.inner.read(path, limit)
    }

    fn read_files(&self, paths: &[PathBuf], limit: u64) -> Vec<Observation<Vec<u8>>> {
        if self.expired() {
            return paths
                .iter()
                .map(|_| Observation::Failed(io::Error::other(TIMEOUT_HINT)))
                .collect();
        }
        self.inner.read_files(paths, limit)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.inner.write(path, bytes)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.inner.remove(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn canonical(&self, path: &Path) -> PathBuf {
        self.inner.canonical(path)
    }

    fn join(&self, base: &Path, path: &Path) -> PathBuf {
        self.inner.join(base, path)
    }

    fn files(&self, root: &Path, glob: Option<&str>, listing: Listing) -> io::Result<Listed> {
        let mut walk = WalkBuilder::new(root);
        walk.standard_filters(listing != Listing::All)
            .hidden(false)
            .filter_entry(move |entry| {
                entry.depth() == 0 || {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let dir = entry.file_type().is_some_and(|kind| kind.is_dir());
                    !is_noise_dir_name(&name) && listing.keeps(Path::new(entry.file_name()), dir)
                }
            });
        if let Some(glob) = glob {
            let mut builder = OverrideBuilder::new(root);
            let overrides = builder
                .add(glob)
                .and_then(|builder| builder.build())
                .map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("bad glob: {error}"))
                })?;
            walk.overrides(overrides);
        }
        let mut listed = Listed::default();
        for entry in walk.build() {
            if self.expired() {
                return Err(io::Error::other(TIMEOUT_HINT));
            }
            match entry {
                Ok(entry) if entry.file_type().is_some_and(|kind| kind.is_file()) => {
                    listed.files.push(entry.into_path());
                }
                Ok(_) => {}
                Err(error) => {
                    let path = walk_path(&error).map(Path::to_path_buf);
                    if let (Some(path), Some(error)) = (path, error.into_io_error()) {
                        if error.kind() != io::ErrorKind::NotFound {
                            listed.failed.push((path, error));
                        }
                    }
                }
            }
        }
        Ok(listed)
    }

    fn spawn(
        &self,
        launcher: &Launcher,
        dir: Option<&Path>,
        program: &OsStr,
        args: &[OsString],
        how: Spawn,
    ) -> io::Result<Process> {
        self.inner.spawn(launcher, dir, program, args, how)
    }
}

/// 遍历报错指向的路径（若有）。
fn walk_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            walk_path(err)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_tools::workspace::Local;

    #[test]
    fn broad_roots_are_the_home_data_dir_and_their_ancestors() {
        let home = Path::new("/Users/someone");
        let data = Path::new("/Users/someone/.rumi");
        for root in ["/", "/Users", "/Users/someone", "/Users/someone/.rumi"] {
            assert!(too_broad(Path::new(root), Some(home), Some(data)), "{root}");
        }
        for root in [
            "/Users/someone/project",
            "/Users/someone/.rumi/notes",
            "/tmp/other",
        ] {
            assert!(
                !too_broad(Path::new(root), Some(home), Some(data)),
                "{root}"
            );
        }
        assert!(too_broad(Path::new("/"), None, None));
    }

    #[test]
    fn listing_skips_build_caches() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-search-guard-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        for folder in ["src", "cargo-target", "node_modules", "target"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("a.rs"), "needle\n").unwrap();
        }
        let bounded = Bounded::new(Arc::new(Local), SEARCH_TIMEOUT);
        let listed = bounded.files(&dir, None, Listing::Visible).unwrap();
        let files: Vec<String> = listed
            .files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, ["a.rs"], "只应留下 src 下的文件：{listed:?}");
        assert_eq!(listed.files.len(), 1);
        assert!(listed.files[0].starts_with(dir.join("src")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_budget_stops_the_walk() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-search-timeout-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "needle\n").unwrap();
        let bounded = Bounded::new(Arc::new(Local), Duration::ZERO);
        let error = bounded.files(&dir, None, Listing::Visible).unwrap_err();
        assert!(error.to_string().contains("查找超时"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
