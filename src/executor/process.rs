use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_OUTPUT: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Process {
    program: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<Vec<String>>,
    operations: BTreeMap<String, Vec<String>>,
}

impl Process {
    pub(super) fn program(&self) -> &Path {
        &self.program
    }

    pub(super) fn with_probe(program: PathBuf, probe: Vec<String>) -> Self {
        Self {
            program,
            operations: BTreeMap::from([("health".into(), probe.clone())]),
            probe: Some(probe),
        }
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if !self.program.is_absolute() || !crate::process_util::is_executable_file(&self.program) {
            return Err("process.program 须为可执行文件的绝对路径".into());
        }
        if self.operations.is_empty()
            || self.operations.len() > 32
            || self.operations.keys().any(|name| {
                name.is_empty()
                    || name.len() > 32
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
        {
            return Err("process.operations 须登记 1–32 个小写操作名".into());
        }
        if self
            .operations
            .values()
            .chain(self.probe.iter())
            .any(|args| {
                args.len() > 32
                    || args
                        .iter()
                        .any(|arg| arg.len() > 2048 || arg.contains('\0'))
            })
        {
            return Err("process 参数过长或含 NUL".into());
        }
        Ok(())
    }

    pub(super) fn names(&self) -> Vec<String> {
        self.operations.keys().cloned().collect()
    }

    pub(crate) fn operation(&self, name: &str) -> Result<&[String], String> {
        self.operations
            .get(name.trim())
            .map(Vec::as_slice)
            .ok_or_else(|| format!("未登记的操作；可用：{}", self.names().join("、")))
    }

    pub(crate) async fn probe(&self, directory: &Path) -> Result<String, String> {
        let args = self
            .probe
            .as_deref()
            .ok_or("未配置 process.probe；未运行")?;
        self.run(directory, args).await
    }

    pub(crate) async fn run(&self, directory: &Path, args: &[String]) -> Result<String, String> {
        let (status, text) = self.run_output(directory, args, false).await?;
        if !status.success() {
            return Err(format!(
                "进程退出失败（{status}）；如有外部副作用，先核对再重试"
            ));
        }
        if text.is_empty() {
            return Err("进程退出成功但没有回执".into());
        }
        Ok(text)
    }

    pub(super) async fn run_output(
        &self,
        directory: &Path,
        args: &[String],
        capture_error: bool,
    ) -> Result<(std::process::ExitStatus, String), String> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(args)
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(if capture_error {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .env(crate::security::perm::TASK_ENV, "1")
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动进程失败：{error}"))?;
        let _group = ProcessGroup(child.id());
        let stdout = child.stdout.take().expect("piped process stdout");
        let stderr = child.stderr.take();
        tokio::time::timeout(TIMEOUT, async {
            let (mut output, error_output) = tokio::try_join!(read_output(stdout), async {
                match stderr {
                    Some(stream) => read_output(stream).await,
                    None => Ok(Vec::new()),
                }
            })?;
            let status = child
                .wait()
                .await
                .map_err(|error| format!("等待进程失败：{error}"))?;
            if !status.success() && output.is_empty() {
                output = error_output;
            }
            let text = String::from_utf8(output).map_err(|_| "进程回执不是 UTF-8")?;
            Ok((status, text.trim().to_owned()))
        })
        .await
        .map_err(|_| "进程超时；如有外部副作用，先核对再重试")?
    }
}

async fn read_output(stream: impl AsyncRead + Unpin) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    stream
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut output)
        .await
        .map_err(|error| format!("读取进程回执失败：{error}"))?;
    if output.len() as u64 > MAX_OUTPUT {
        return Err("进程回执超过 64 KiB".into());
    }
    Ok(output)
}

struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        crate::agent::llm::kill_pid(self.0);
    }
}
