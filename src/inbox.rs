//! Local, bounded message inbox owned by the online workspace TUI.
//! 按会话 key（工作区哈希＋tmux 会话或 `RUMI_SESSION`）寻址：同工作区可并排多个会话，同一会话只允许一个在线 TUI。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as BlockingStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

const MAX_BYTES: usize = 64 * 1024;
const MAX_PENDING: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// 顶替时等原窗口放锁的时间：它收到请求后要退事件循环、还原终端、删掉自己的 socket。
const TAKEOVER_WAIT: Duration = Duration::from_secs(2);
/// 控制帧靠 NUL 开头与用户消息区分（消息都是人话，不会以它开头）。
const TAKEOVER: &str = "\u{0}takeover";

fn endpoint(root: &Path, id: &str) -> anyhow::Result<PathBuf> {
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        bail!("会话 ID 不对（在目标窗口输入 /session 可查看）");
    }
    let dir = root.join("inbox");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        bail!("本地消息目录权限不安全，无法启动：{}", dir.display());
    }
    Ok(dir.join(format!("{id}.sock")))
}

fn root() -> anyhow::Result<PathBuf> {
    let dir = crate::data_dir().context("找不到用户主目录")?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) struct Inbox {
    pub(crate) rx: mpsc::Receiver<String>,
    /// 本窗口正在执行（生成／压缩／更新）：此时后来的窗口不让顶替（由事件循环每轮写入）。
    pub(crate) busy: Arc<AtomicBool>,
    /// 后来的窗口请求顶替（本窗口空闲才发得进来）：事件循环收到就退出。
    pub(crate) evict: mpsc::Receiver<()>,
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
        if lock.try_lock().is_err() {
            match ask_takeover(&path) {
                Some(true) => wait_for_lock(&lock)?,   // 原窗口空闲，答应让位：等它放锁再接
                Some(false) => bail!("这个会话正在执行，等它这轮结束再开"),
                None => bail!("同一会话只能开一个窗口：这个会话已经在别处打开了"),
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
            Ok(_) => bail!("本地消息通道被别的文件占用了，无法启动"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let listener = UnixListener::bind(&path).context("无法接收其他窗口发来的消息")?;
        let (tx, rx) = mpsc::channel(MAX_PENDING);
        let (evict_tx, evict) = mpsc::channel(1);
        let busy = Arc::new(AtomicBool::new(false));
        let task_busy = busy.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = tokio::time::timeout(IO_TIMEOUT, receive(stream, &tx, &evict_tx, &task_busy)).await;
            }
        });
        Ok(Self { rx, busy, evict, path, task, _lock: lock })
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}

async fn receive(mut stream: UnixStream, tx: &mpsc::Sender<String>, evict: &mpsc::Sender<()>, busy: &AtomicBool) -> io::Result<()> {
    let mut bytes = Vec::new();
    (&mut stream).take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes).await?;
    let reply: &[u8] = match String::from_utf8(bytes) {
        // 顶替请求：没在执行就答应（并让事件循环退出），在执行就明说忙。
        Ok(text) if text == TAKEOVER => if !busy.load(Ordering::Relaxed) && evict.try_send(()).is_ok() { b"idle" } else { b"busy" },
        Ok(text) if text.len() <= MAX_BYTES && !text.trim().is_empty() => match tx.try_send(text) {
            Ok(()) => b"queued",
            Err(mpsc::error::TrySendError::Full(_)) => b"full",
            Err(mpsc::error::TrySendError::Closed(_)) => b"closed",
        },
        _ => b"invalid",
    };
    stream.write_all(reply).await
}

/// 问占着会话的窗口愿不愿意让位：`Some(true)` 空闲已答应退出，`Some(false)` 正在执行，`None` 问不到（没有活着的窗口）。
fn ask_takeover(path: &Path) -> Option<bool> {
    let mut stream = BlockingStream::connect(path).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.write_all(TAKEOVER.as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut reply = String::new();
    stream.take(32).read_to_string(&mut reply).ok()?;
    match reply.as_str() {
        "idle" => Some(true),
        "busy" => Some(false),
        _ => None,
    }
}

/// 原窗口答应让位后等它放锁（它退出时会删掉自己的 socket，锁放了才轮到我们接）。
fn wait_for_lock(lock: &File) -> anyhow::Result<()> {
    let deadline = Instant::now() + TAKEOVER_WAIT;
    while lock.try_lock().is_err() {
        if Instant::now() >= deadline { bail!("原窗口没有及时让位，稍后重开"); }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub(crate) fn send(id: &str, text: &str) -> anyhow::Result<()> {
    send_at(&root()?, id, text)
}

fn send_at(root: &Path, id: &str, text: &str) -> anyhow::Result<()> {
    if text.trim().is_empty() || text.len() > MAX_BYTES {
        bail!("消息不能为空，也不能超过 {} KB", MAX_BYTES / 1024);
    }
    let mut stream = BlockingStream::connect(endpoint(root, id)?).context("目标窗口没打开，消息未发送")?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let reply = (|| -> io::Result<String> {
        stream.write_all(text.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut reply = String::new();
        stream.take(32).read_to_string(&mut reply)?;
        Ok(reply)
    })()
    .context("没收到确认，消息可能已经送达；先看一眼目标窗口再决定是否重发")?;
    match reply.as_str() {
        "queued" => Ok(()),
        "full" => bail!("对方待处理的消息已满，未发送"),
        "closed" | "invalid" => bail!("对方没有接收这条消息，未发送"),
        _ => bail!("不确定是否送达；先看一眼目标窗口再决定是否重发"),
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
        inbox.busy.store(true, Ordering::Relaxed);   // 在执行：后来的不让顶替
        assert!(Inbox::open_at(&root, id).is_err());
        let dir = root.clone();
        tokio::task::spawn_blocking(move || {
            for i in 0..MAX_PENDING {
                send_at(&dir, id, &format!("任务 {i}")).unwrap();
            }
            assert!(send_at(&dir, id, "queue full").unwrap_err().to_string().contains("已满"));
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

    #[tokio::test]
    async fn idle_owner_steps_aside_for_a_later_window_but_a_busy_one_does_not() {
        let root = PathBuf::from(format!("/tmp/rumi-ipc-take-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let id = "fedcba0987654321";
        let mut old = Inbox::open_at(&root, id).unwrap();
        old.busy.store(true, Ordering::Relaxed);
        let probe = root.clone();
        let busy = tokio::task::spawn_blocking(move || Inbox::open_at(&probe, id).map(|_| ())).await.unwrap();
        assert!(busy.err().unwrap().to_string().contains("正在执行"));
        old.busy.store(false, Ordering::Relaxed);
        let probe = root.clone();
        let newcomer = tokio::task::spawn_blocking(move || Inbox::open_at(&probe, id));
        assert!(old.evict.recv().await.is_some(), "空闲的原窗口应当收到顶替请求");
        drop(old);   // 原窗口退出：删 socket、放锁
        drop(newcomer.await.unwrap().expect("空闲的原窗口应当让位"));
        fs::remove_dir_all(root).unwrap();
    }
}
