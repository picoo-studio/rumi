//! External terminal links return to their source TUI, never directly to the hub.

use std::collections::HashMap;
use std::io;

use tokio::sync::{mpsc, oneshot};

const MAX_URI: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Option,
    Explain,
    Exception,
    Reference,
    Locate,
    Defer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TermUri {
    pub source: String,
    pub kind: LinkKind,
    pub task: String,
    pub question: String,
    pub version: String,
    pub option: Option<String>,
    pub explanation: Option<String>,
    pub reference: Option<usize>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl TermUri {
    pub(crate) fn parse(uri: &str) -> io::Result<Self> {
        if uri.len() > MAX_URI || !uri.is_ascii() || uri.bytes().any(|b| b <= b' ' || b == 127) {
            return Err(invalid("无效的终端链接"));
        }
        let (kind, query) = uri
            .strip_prefix("rumi://term/v1/")
            .and_then(|rest| rest.split_once('?'))
            .ok_or_else(|| invalid("不支持的终端链接版本"))?;
        let kind = match kind {
            "option" => LinkKind::Option,
            "explain" => LinkKind::Explain,
            "exception" => LinkKind::Exception,
            "reference" => LinkKind::Reference,
            "locate" => LinkKind::Locate,
            "defer" => LinkKind::Defer,
            _ => return Err(invalid("不支持的终端词条")),
        };
        let mut fields = HashMap::new();
        for field in query.split('&') {
            let (key, value) = field
                .split_once('=')
                .ok_or_else(|| invalid("无效的终端链接参数"))?;
            if !matches!(
                key,
                "source" | "task" | "question" | "version" | "option" | "explanation" | "reference"
            ) || fields.insert(key, decode(value)?).is_some()
            {
                return Err(invalid("未知或重复的终端链接参数"));
            }
        }
        let mut required = |key| {
            fields
                .remove(key)
                .ok_or_else(|| invalid("终端链接缺少绑定"))
        };
        let source = required("source")?;
        if source.len() != 32 || !source.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("无效的来源终端标识"));
        }
        let task = required("task")?;
        let question = required("question")?;
        let version = required("version")?;
        let option = fields.remove("option");
        let explanation = fields.remove("explanation");
        let reference = fields
            .remove("reference")
            .map(|value| {
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid("无效的说明引用"));
                }
                value.parse().map_err(|_| invalid("无效的说明引用"))
            })
            .transpose()?;
        let valid = match kind {
            LinkKind::Option => option.is_some() && explanation.is_none() && reference.is_none(),
            LinkKind::Explain | LinkKind::Exception => {
                option.is_none() && explanation.is_some() && reference.is_none()
            }
            LinkKind::Reference => option.is_none() && explanation.is_some() && reference.is_some(),
            LinkKind::Locate | LinkKind::Defer => {
                option.is_none() && explanation.is_none() && reference.is_none()
            }
        };
        if !valid {
            return Err(invalid("词条类型与参数不匹配"));
        }
        Ok(Self {
            source,
            kind,
            task,
            question,
            version,
            option,
            explanation,
            reference,
        })
    }
}

fn decode(value: &str) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut rest = value.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = rest.get(1..3).ok_or_else(|| invalid("无效的链接编码"))?;
            let hex = std::str::from_utf8(hex).map_err(|_| invalid("无效的链接编码"))?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| invalid("无效的链接编码"))?);
            rest = &rest[3..];
        } else if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            bytes.push(byte);
            rest = tail;
        } else {
            return Err(invalid("无效的链接编码"));
        }
    }
    let text = String::from_utf8(bytes).map_err(|_| invalid("无效的链接编码"))?;
    if text.is_empty() || text.len() > 1024 || text.chars().any(char::is_control) {
        return Err(invalid("无效的链接标识"));
    }
    Ok(text)
}

pub(crate) struct Request {
    pub link: TermUri,
    pub reply: oneshot::Sender<Result<(), String>>,
}

#[cfg(unix)]
mod local {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::timeout;

    use crate::wire::{read_msg, write_msg};

    const WAIT: Duration = Duration::from_secs(3);

    fn directory(source: &str) -> PathBuf {
        // Keep the socket below Unix's path-length limit, including on macOS.
        PathBuf::from("/tmp").join(format!("rumi-term-{source}"))
    }

    pub(crate) struct Bridge {
        source: String,
        worker: Option<tokio::task::JoinHandle<()>>,
    }

    impl Bridge {
        pub(crate) fn start(tx: mpsc::Sender<Request>) -> io::Result<Self> {
            let mut random = [0u8; 16];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            let source: String = random.iter().map(|b| format!("{b:02x}")).collect();
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(directory(&source))?;
            let mut bridge = Self {
                source,
                worker: None,
            };
            let listener = UnixListener::bind(directory(&bridge.source).join("open.sock"))?;
            let source = bridge.source.clone();
            bridge.worker = Some(tokio::spawn(async move {
                loop {
                    let (mut stream, _) = match listener.accept().await {
                        Ok(connection) => connection,
                        Err(error) => {
                            crate::log_err_here(&format!("终端链接监听失败: {error}"));
                            break;
                        }
                    };
                    let result = timeout(WAIT, async {
                        // Bound the frame before allocating, rather than accepting a full hub frame.
                        let size = stream.read_u32_le().await? as usize;
                        if size > MAX_URI + 2 {
                            return Err(invalid("终端链接过长"));
                        }
                        let mut bytes = vec![0; size];
                        stream.read_exact(&mut bytes).await?;
                        let raw: String = serde_json::from_slice(&bytes)
                            .map_err(|_| invalid("无效的终端链接请求"))?;
                        let outcome = match TermUri::parse(&raw) {
                            Ok(link) if link.source == source => {
                                let (reply, received) = oneshot::channel();
                                tx.send(Request { link, reply }).await.map_err(|_| {
                                    io::Error::new(io::ErrorKind::BrokenPipe, "来源终端已退出")
                                })?;
                                received.await.map_err(|_| {
                                    io::Error::new(io::ErrorKind::BrokenPipe, "来源终端未确认")
                                })?
                            }
                            Ok(_) => Err("链接不属于此终端".into()),
                            Err(error) => Err(error.to_string()),
                        };
                        write_msg(&mut stream, &outcome).await
                    })
                    .await;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            crate::log_err_here(&format!("终端链接请求失败: {error}"))
                        }
                        Err(_) => crate::log_err_here("终端链接请求超时；不自动重放"),
                    }
                }
            }));
            Ok(bridge)
        }

        pub(crate) fn source(&self) -> &str {
            &self.source
        }
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            if let Some(worker) = &self.worker {
                worker.abort();
            }
            for result in [
                std::fs::remove_file(directory(&self.source).join("open.sock")),
                std::fs::remove_dir(directory(&self.source)),
            ] {
                if let Err(error) = result {
                    if error.kind() != io::ErrorKind::NotFound {
                        crate::log_err_here(&format!("清理终端链接入口失败: {error}"));
                    }
                }
            }
        }
    }

    pub(crate) async fn forward(raw: &str) -> io::Result<()> {
        let link = TermUri::parse(raw)?;
        timeout(WAIT, async {
            let mut stream = UnixStream::connect(directory(&link.source).join("open.sock"))
                .await
                .map_err(|error| {
                    io::Error::new(error.kind(), "来源终端不可用；未转发到其他终端")
                })?;
            write_msg(&mut stream, &raw).await?;
            let outcome: Result<(), String> = read_msg(&mut stream).await?;
            outcome.map_err(|message| io::Error::new(io::ErrorKind::PermissionDenied, message))
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "终端链接结果未知，请在来源终端核对；不自动重试",
            )
        })?
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn uri(source: &str) -> String {
            format!("rumi://term/v1/option?task=t&question=q&version=v&option=o&source={source}")
        }

        #[tokio::test]
        async fn source_bridge_routes_only_to_owner_and_cleans_up() {
            let (tx, mut rx) = mpsc::channel(1);
            let bridge = Bridge::start(tx).unwrap();
            let (other_tx, mut other_rx) = mpsc::channel(1);
            let other = Bridge::start(other_tx).unwrap();
            let path = directory(bridge.source());
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let raw = uri(bridge.source());
            let forward = tokio::spawn(async move { super::forward(&raw).await });
            let request = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
            assert_eq!(request.link.task, "t");
            assert!(other_rx.try_recv().is_err());
            request.reply.send(Ok(())).unwrap();
            forward.await.unwrap().unwrap();

            let mut wrong = UnixStream::connect(path.join("open.sock")).await.unwrap();
            write_msg(&mut wrong, &uri(other.source())).await.unwrap();
            let outcome: Result<(), String> =
                timeout(WAIT, read_msg(&mut wrong)).await.unwrap().unwrap();
            assert_eq!(outcome, Err("链接不属于此终端".into()));
            assert!(rx.try_recv().is_err());
            assert!(other_rx.try_recv().is_err());
            let raw = uri(bridge.source());
            drop(bridge);
            assert!(!path.exists());
            assert!(super::forward(&raw).await.is_err());
        }

        #[tokio::test]
        async fn rejection_is_reported_to_cli_without_retry() {
            let (tx, mut rx) = mpsc::channel(1);
            let bridge = Bridge::start(tx).unwrap();
            let raw = uri(bridge.source());
            let forward = tokio::spawn(async move { super::forward(&raw).await });
            let request = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
            request.reply.send(Err("问题已更新".into())).unwrap();
            assert!(forward
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("问题已更新"));
            assert!(rx.try_recv().is_err());
        }
    }
}

#[cfg(not(unix))]
mod local {
    use super::*;

    pub(crate) struct Bridge;

    impl Bridge {
        pub(crate) fn start(_: mpsc::Sender<Request>) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "外部终端链接入口仅支持 macOS/Linux",
            ))
        }

        pub(crate) fn source(&self) -> &str {
            ""
        }
    }

    pub(crate) async fn forward(_: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "外部终端链接入口仅支持 macOS/Linux",
        ))
    }
}

pub(crate) use local::{forward, Bridge};

pub(crate) async fn entry(args: &[String]) -> io::Result<()> {
    let [uri] = args else {
        return Err(invalid("用法: rumi open 'rumi://term/v1/…'"));
    };
    forward(uri).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn strict_parser_accepts_encoded_bindings_and_reference_identity() {
        let raw = format!("rumi://term/v1/option?task=t%2Fa&question=%E9%97%AE%E9%A2%98&version=v%2B1&option=a%26b&source={SOURCE}");
        let link = TermUri::parse(&raw).unwrap();
        assert_eq!(link.task, "t/a");
        assert_eq!(link.question, "问题");
        assert_eq!(link.version, "v+1");
        assert_eq!(link.option.as_deref(), Some("a&b"));
        let raw = format!("rumi://term/v1/reference?task=t&question=q&version=v&explanation=e&reference=0&source={SOURCE}");
        assert_eq!(TermUri::parse(&raw).unwrap().reference, Some(0));
        for kind in ["locate", "defer"] {
            let raw = format!("rumi://term/v1/{kind}?task=t&question=q&version=v&source={SOURCE}");
            let parsed = TermUri::parse(&raw).unwrap();
            assert!(matches!(parsed.kind, LinkKind::Locate | LinkKind::Defer));
            for extra in ["&option=o", "&explanation=e", "&reference=0"] {
                assert!(TermUri::parse(&format!("{raw}{extra}")).is_err());
            }
        }
    }

    #[test]
    fn strict_parser_rejects_ambiguous_malformed_or_unbound_links() {
        let base =
            format!("rumi://term/v1/option?task=t&question=q&version=v&option=o&source={SOURCE}");
        for raw in [
            base.replace("v1", "v2"),
            base.replace("rumi://term", "https://term"),
            base.replace("/option?", "/unknown?"),
            base.replace("task=t", "task="),
            base.replace("task=t", "task=%"),
            base.replace("task=t", "task=%GG"),
            base.replace("task=t", "task=%FF"),
            base.replace("task=t", "task=%1B"),
            base.replace("task=t", "task=t#fragment"),
            base.replace("task=t", "task=t+1"),
            base.replace("task=t", "task=中文"),
            base.replace("&option=o", ""),
            base.replace("&version=v", ""),
            base.replace(&format!("&source={SOURCE}"), ""),
            base.replace(SOURCE, "../open"),
            format!("{base}&task=other"),
            format!("{base}&unknown=x"),
            format!("{base}&explanation=e"),
            format!("{base}&reference=0"),
            format!("{base}\n"),
            format!("{base}{}", "x".repeat(MAX_URI)),
        ] {
            assert!(TermUri::parse(&raw).is_err(), "unexpected accepted input");
        }
    }
}
