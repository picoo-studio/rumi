use std::{path::Path, process::Stdio, time::Duration};

use serde::Deserialize;
use tokio::io::AsyncReadExt;

const OUTPUT_LIMIT: u64 = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    text: String,
}

pub(crate) async fn run(data: &Path, name: &str) -> Result<String, String> {
    if name.is_empty()
        || name.len() > 48
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("用法：!rumi run-read <名称>（只允许字母、数字、- 和 _）".into());
    }
    let mut path = data.join("runtime/integrations/read").join(name);
    let meta = match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            path = data.join("integrations/read").join(name);
            std::fs::symlink_metadata(&path)
        }
        result => result,
    }
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("未安装只读执行器：{name}")
        } else {
            format!("无法读取执行器 {name}：{error}")
        }
    })?;
    if !meta.is_file() {
        return Err(format!("执行器 {name} 必须是普通文件，不能是链接"));
    }
    let path = std::fs::canonicalize(path).map_err(|error| format!("无法定位执行器：{error}"))?;
    tokio::time::timeout(TIMEOUT, execute(&path))
        .await
        .map_err(|_| format!("执行器 {name} 查询超时"))?
}

async fn execute(path: &Path) -> Result<String, String> {
    let mut command = tokio::process::Command::new(path);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动执行器：{error}"))?;
    let stdout = child.stdout.take().ok_or("执行器未提供 stdout")?;
    let mut bytes = Vec::new();
    stdout
        .take(OUTPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("读取执行器输出失败：{error}"))?;
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err("执行器输出超过 16 KiB".into());
    }
    let status = child
        .wait()
        .await
        .map_err(|error| format!("等待执行器失败：{error}"))?;
    if !status.success() {
        return Err(format!("执行器退出失败：{status}"));
    }
    let mut output: Output =
        serde_json::from_slice(&bytes).map_err(|error| format!("执行器 JSON 输出无效：{error}"))?;
    output
        .text
        .retain(|ch| !ch.is_control() || ch == '\n' || ch == '\t');
    if output.text.trim().is_empty() {
        return Err("执行器返回空结果".into());
    }
    Ok(output.text)
}
