use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime};

fn cleanup(root: &Path, now: SystemTime) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_dir()
            && now
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age > Duration::from_secs(3600))
        {
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

pub(crate) fn scratch() -> PathBuf {
    static INIT: Once = Once::new();
    let root = std::env::current_dir().unwrap().join("target/rumi-test");
    INIT.call_once(|| {
        fs::create_dir_all(&root).expect("create test scratch root");
        cleanup(&root, SystemTime::now()).expect("clean expired test scratch directories");
    });
    let dir = root.join(format!(
        "{}-{}",
        std::process::id(),
        rumi_core::protocol::nid()
    ));
    fs::create_dir(&dir).expect("create unique test scratch directory");
    dir
}
