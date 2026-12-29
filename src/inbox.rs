//! Local, bounded message inbox owned by the online workspace TUI.
//! 按会话 key（工作区哈希＋tmux 会话或 `RUMI_SESSION`）寻址：同工作区可并排多个会话，同一会话只允许一个在线 TUI。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as BlockingStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

const MAX_BYTES: usize = 64 * 1024;
const MAX_PENDING: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn endpoint(root: &Path, id: &str) -> anyhow::Result<PathBuf> {
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        bail!("无效的 Rumi 会话 ID；在目标窗口运行 /session 查看");
    }
    let dir = root.join("inbox");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        bail!("Rumi 收件箱目录须为私有目录（0700）：{}", dir.display());
    }
    Ok(dir.join(format!("{id}.sock")))
}

fn root() -> anyhow::Result<PathBuf> {
    let dir = crate::data_dir().context("找不到 HOME 目录")?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) struct Inbox {
    pub(crate) rx: mpsc::Receiver<String>,
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
    _lock: File,
}

impl Inbox {
    pub(crate) fn open(id: &str) -> anyhow::Result<Self> {
        Self::open_at(&root()?, id)
    }

    fn open_at(root: &Path, id: &str) -> anyhow::Result<Self> {
        let path = endpoint(root, id)?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path.with_extension("lock"))?;
        lock.try_lock().context("此 Rumi 会话已在线，或无法取得会话锁（同一会话只允许一个 TUI；另开会话请换一个 tmux 会话或设 RUMI_SESSION）")?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => bail!("收件箱路径已被非 socket 文件占用"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let listener = UnixListener::bind(&path).context("无法监听 Rumi 本地收件箱")?;
        let (tx, rx) = mpsc::channel(MAX_PENDING);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = tokio::time::timeout(IO_TIMEOUT, receive(stream, &tx)).await;
            }
        });
        Ok(Self { rx, path, task, _lock: lock })
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}

async fn receive(mut stream: UnixStream, tx: &mpsc::Sender<String>) -> io::Result<()> {
    let mut bytes = Vec::new();
    (&mut stream).take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes).await?;
    let reply: &[u8] = match String::from_utf8(bytes) {
        Ok(text) if text.len() <= MAX_BYTES && !text.trim().is_empty() => match tx.try_send(text) {
            Ok(()) => b"queued",
            Err(mpsc::error::TrySendError::Full(_)) => b"full",
            Err(mpsc::error::TrySendError::Closed(_)) => b"closed",
        },
        _ => b"invalid",
    };
    stream.write_all(reply).await
}

pub(crate) fn send(id: &str, text: &str) -> anyhow::Result<()> {
    send_at(&root()?, id, text)
}

fn send_at(root: &Path, id: &str, text: &str) -> anyhow::Result<()> {
    if text.trim().is_empty() || text.len() > MAX_BYTES {
        bail!("消息不能为空，且不能超过 {MAX_BYTES} 字节");
    }
    let mut stream = BlockingStream::connect(endpoint(root, id)?).context("目标 Rumi 会话不在线或无法连接；未投递")?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let reply = (|| -> io::Result<String> {
        stream.write_all(text.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut reply = String::new();
        stream.take(32).read_to_string(&mut reply)?;
        Ok(reply)
    })()
    .context("投递确认缺失，可能已入队；请先查看目标会话，不要盲目重发")?;
    match reply.as_str() {
        "queued" => Ok(()),
        "full" => bail!("目标会话队列已满，未入队"),
        "closed" | "invalid" => bail!("目标会话拒绝消息，未入队"),
        _ => bail!("投递结果不明，请先查看目标会话，不要盲目重发"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queues_once_rejects_duplicate_owner_and_reports_offline() {
        let root = PathBuf::from(format!("/tmp/rumi-ipc-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let id = "1234567890abcdef";
        assert!(endpoint(&root, "../escape").is_err());
        let mut inbox = Inbox::open_at(&root, id).unwrap();
        assert!(Inbox::open_at(&root, id).is_err());
        let dir = root.clone();
        tokio::task::spawn_blocking(move || {
            for i in 0..MAX_PENDING {
                send_at(&dir, id, &format!("任务 {i}")).unwrap();
            }
            assert!(send_at(&dir, id, "queue full").unwrap_err().to_string().contains("队列已满"));
        })
        .await
        .unwrap();
        for i in 0..MAX_PENDING {
            assert_eq!(inbox.rx.try_recv().unwrap(), format!("任务 {i}"));
        }
        assert!(inbox.rx.try_recv().is_err());
        drop(inbox);
        assert!(send_at(&root, id, "now offline").is_err());
        drop(Inbox::open_at(&root, id).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
