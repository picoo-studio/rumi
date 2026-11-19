use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime};

pub(crate) fn isolated(name: &str) -> bool {
    const CHILD: &str = "RUMI_ISOLATED_TEST";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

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
    let root = std::env::temp_dir().join("rumi-test");
    INIT.call_once(|| {
        fs::create_dir_all(&root).expect("create test scratch root");
        cleanup(&root, SystemTime::now()).expect("clean expired test scratch directories");
    });
    let dir = root.join(format!("{}-{}", std::process::id(), crate::protocol::nid()));
    fs::create_dir(&dir).expect("create unique test scratch directory");
    dir
}

#[test]
fn scratch_directories_are_unique_and_outside_target() {
    let first = scratch();
    let second = scratch();
    assert_ne!(first, second);
    assert_eq!(
        first.parent(),
        Some(std::env::temp_dir().join("rumi-test").as_path())
    );
    assert!(first.is_dir() && second.is_dir());
    fs::remove_dir(first).unwrap();
    fs::remove_dir(second).unwrap();
}

#[test]
fn cleanup_removes_only_expired_directories_without_following_symlinks() {
    let root = scratch();
    let old = root.join("old");
    let fresh = root.join("fresh");
    let file = root.join("file");
    fs::create_dir(&old).unwrap();
    fs::create_dir(&fresh).unwrap();
    fs::write(&file, "keep").unwrap();
    let now = SystemTime::now();
    fs::File::open(&old)
        .unwrap()
        .set_modified(now - Duration::from_secs(3601))
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&old, root.join("link")).unwrap();
    cleanup(&root, now).unwrap();
    assert!(!old.exists());
    assert!(fresh.is_dir());
    assert!(file.is_file());
    #[cfg(unix)]
    assert!(fs::symlink_metadata(root.join("link"))
        .unwrap()
        .is_symlink());
    fs::remove_dir_all(root).unwrap();
}
