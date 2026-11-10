use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

const MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/picoo-studio/rumi-releases/main/latest.json";
const ASSET_PREFIX: &str = "https://raw.githubusercontent.com/picoo-studio/rumi-releases/";
const MAX_BINARY: u64 = 128 * 1024 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
const VERSION: &str = env!("CARGO_PKG_VERSION");
type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Deserialize)]
struct Manifest {
    schema: u32,
    version: semver::Version,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    target: String,
    url: String,
    sha256: String,
    size: u64,
}

fn target() -> Result<&'static str, Error> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        _ => Err("公网更新暂只支持 macOS arm64/x64 和 Linux x64".into()),
    }
}

fn client(timeout: Duration) -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("rumi/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?)
}

impl Manifest {
    fn asset(&self) -> Result<&Asset, Error> {
        if self.schema != 1 {
            return Err("不支持的更新清单格式".into());
        }
        let current = semver::Version::parse(VERSION)?;
        if self.version < current || !self.version.pre.is_empty() {
            return Err("拒绝降级或非稳定版本".into());
        }
        let target = target()?;
        let mut matches = self.assets.iter().filter(|a| a.target == target);
        let asset = matches.next().ok_or("更新清单缺少本机平台")?;
        if matches.next().is_some() {
            return Err("更新清单包含重复平台".into());
        }
        let path = asset
            .url
            .strip_prefix(ASSET_PREFIX)
            .ok_or("更新地址不可信")?;
        let (revision, name) = path.split_once('/').ok_or("更新地址格式错误")?;
        if revision.len() != 40
            || !revision.bytes().all(|c| c.is_ascii_hexdigit())
            || name != format!("rumi-{target}")
        {
            return Err("更新地址必须指向不可变资产提交".into());
        }
        if asset.size == 0
            || asset.size > MAX_BINARY
            || asset.sha256.len() != 64
            || !asset.sha256.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err("更新大小或 SHA-256 无效".into());
        }
        Ok(asset)
    }
}

async fn fetch_manifest(client: &reqwest::Client, url: &str) -> Result<Manifest, Error> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() as u64 + chunk.len() as u64 > MAX_MANIFEST {
            return Err("更新清单过大".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    manifest.asset()?;
    Ok(manifest)
}

async fn check() -> Result<Option<String>, Error> {
    let manifest = fetch_manifest(&client(Duration::from_secs(8))?, MANIFEST_URL).await?;
    Ok(
        (manifest.version > semver::Version::parse(VERSION)?).then(|| {
            format!(
                "发现 rumi {}（当前 {VERSION}）；运行 rumi upgrade install 安装，不自动重启",
                manifest.version
            )
        }),
    )
}

pub(crate) fn spawn_check(
    data: PathBuf,
    report: impl FnOnce(String) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    spawn_check_with(data, check(), report)
}

fn spawn_check_with(
    data: PathBuf,
    check: impl std::future::Future<Output = Result<Option<String>, Error>> + Send + 'static,
    report: impl FnOnce(String) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        match check.await {
            Ok(Some(text)) => report(text),
            Ok(None) => {}
            Err(error) => {
                let text =
                    format!("版本检查失败: {error}；不影响启动，可用 rumi upgrade check 重试");
                crate::log_err(&data, &text);
                report(text);
            }
        }
    })
}

pub(crate) async fn entry(args: &[String]) -> Result<(), Error> {
    match args.first().map(String::as_str) {
        Some("check") if args.len() == 1 => match check().await? {
            Some(text) => println!("{text}"),
            None => println!("rumi {VERSION} 已是最新版本"),
        },
        Some("install") => {
            let path = match &args[1..] {
                [] => std::env::current_exe()?,
                [flag, path] if flag == "--target" => PathBuf::from(path),
                _ => return Err("用法: rumi upgrade install [--target PATH]".into()),
            };
            let client = client(Duration::from_secs(180))?;
            let manifest = fetch_manifest(&client, MANIFEST_URL).await?;
            let asset = manifest.asset()?;
            let mut response = client.get(&asset.url).send().await?.error_for_status()?;
            let mut staged = Staged::new(&path)?;
            while let Some(chunk) = response.chunk().await? {
                staged.write(&chunk, asset.size)?;
            }
            staged.commit(asset)?;
            println!(
                "已安装 rumi {} 到 {}；现有进程未重启",
                manifest.version,
                path.display()
            );
        }
        _ => return Err("用法: rumi upgrade check | install [--target PATH]".into()),
    }
    Ok(())
}

// 临时文件与目标在同一目录；任何下载、校验或替换失败均保留原文件。
struct Staged {
    path: PathBuf,
    target: PathBuf,
    file: std::fs::File,
    hash: Sha256,
    size: u64,
}

impl Staged {
    fn new(target: &Path) -> Result<Self, Error> {
        let target = std::fs::canonicalize(target)?;
        if !target.is_file() {
            return Err("安装目标必须是已有文件".into());
        }
        let parent = target.parent().ok_or("安装目标没有父目录")?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let path = parent.join(format!(".rumi-upgrade-{}-{nonce}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        Ok(Self {
            path,
            target,
            file,
            hash: Sha256::new(),
            size: 0,
        })
    }

    fn write(&mut self, bytes: &[u8], expected: u64) -> Result<(), Error> {
        if self.size + bytes.len() as u64 > expected.min(MAX_BINARY) {
            return Err("下载大小超过清单限制".into());
        }
        self.file.write_all(bytes)?;
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        Ok(())
    }

    fn commit(self, asset: &Asset) -> Result<(), Error> {
        if self.size != asset.size
            || format!("{:x}", self.hash.clone().finalize()) != asset.sha256.to_ascii_lowercase()
        {
            return Err("更新 SHA-256 或大小校验失败；未覆盖原版本".into());
        }
        let permissions = std::fs::metadata(&self.target)?.permissions();
        self.file.set_permissions(permissions)?;
        self.file.sync_all()?;
        std::fs::rename(&self.path, &self.target)?;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::log_err_here(&format!("清理更新临时文件失败: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            schema: 1,
            version: semver::Version::parse(VERSION).unwrap(),
            assets: vec![Asset {
                target: target().unwrap().into(),
                url: format!(
                    "{ASSET_PREFIX}{}/rumi-{}",
                    "a".repeat(40),
                    target().unwrap()
                ),
                sha256: format!("{:x}", Sha256::digest(b"new binary")),
                size: 10,
            }],
        }
    }

    #[test]
    fn rejects_downgrade_untrusted_mutable_and_duplicate_assets() {
        let mut m = manifest();
        assert!(m.asset().is_ok());
        m.version = semver::Version::new(0, 0, 1);
        assert!(m.asset().unwrap_err().to_string().contains("降级"));
        m = manifest();
        m.assets[0].url = m.assets[0].url.replace(&"a".repeat(40), "main");
        assert!(m.asset().is_err());
        m = manifest();
        m.assets[0].url = m.assets[0]
            .url
            .replace("raw.githubusercontent.com", "example.com");
        assert!(m.asset().is_err());
        m = manifest();
        m.assets.push(manifest().assets.remove(0));
        assert!(m.asset().is_err());
        m = manifest();
        m.assets[0].sha256 = "invalid".into();
        assert!(m.asset().is_err());
        m = manifest();
        m.assets[0].size = MAX_BINARY + 1;
        assert!(m.asset().is_err());
    }

    #[test]
    fn verified_atomic_replace_and_failures_preserve_original() {
        let dir = crate::test_util::scratch();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rumi");
        std::fs::write(&path, b"old binary").unwrap();
        let m = manifest();
        let asset = m.asset().unwrap();
        let mut staged = Staged::new(&path).unwrap();
        staged.write(b"bad binary", asset.size).unwrap();
        assert!(staged.commit(asset).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old binary");
        let mut staged = Staged::new(&path).unwrap();
        staged.write(b"new", asset.size).unwrap();
        assert!(staged.commit(asset).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old binary");
        let mut staged = Staged::new(&path).unwrap();
        assert!(staged.write(b"too many binary bytes", asset.size).is_err());
        drop(staged);
        assert_eq!(std::fs::read(&path).unwrap(), b"old binary");
        let mut staged = Staged::new(&path).unwrap();
        staged.write(b"new binary", asset.size).unwrap();
        staged.commit(asset).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new binary");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_returns_before_check_and_reports_failure() {
        let dir = crate::test_util::scratch();
        let (gate, wait) = tokio::sync::oneshot::channel();
        let (report, result) = tokio::sync::oneshot::channel();
        let task = spawn_check_with(
            dir.clone(),
            async move {
                wait.await.unwrap();
                Err("fixture offline".into())
            },
            move |text| {
                report.send(text).unwrap();
            },
        );
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        gate.send(()).unwrap();
        task.await.unwrap();
        assert!(result.await.unwrap().contains("版本检查失败"));
        let log = std::fs::read_to_string(dir.join("error.log")).unwrap();
        assert!(log.contains("fixture offline"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn startup_reports_new_version_but_not_current() {
        let dir = crate::test_util::scratch();
        let (report, result) = tokio::sync::oneshot::channel();
        spawn_check_with(
            dir.clone(),
            async { Ok(Some("发现新版".into())) },
            move |text| report.send(text).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(result.await.unwrap(), "发现新版");
        spawn_check_with(dir.clone(), async { Ok(None) }, |_| {
            panic!("当前版本不应产生提示")
        })
        .await
        .unwrap();
        assert!(!dir.join("error.log").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn manifest_http_errors_malformed_and_oversized_are_explicit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, body) in [
            ("404 Not Found", "missing".to_string()),
            ("200 OK", "{bad json".into()),
            ("200 OK", " ".repeat(MAX_MANIFEST as usize + 1)),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                socket.read(&mut request).await.unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            assert!(fetch_manifest(&client, &format!("http://{address}"))
                .await
                .is_err());
            server.await.unwrap();
        }
    }
}
