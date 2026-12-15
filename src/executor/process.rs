use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

const MAX_OUTPUT: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(60);
const REST_SLOT: &str = "{@}";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Process {
    program: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<Vec<String>>,
    operations: BTreeMap<String, Vec<String>>,
}

impl Process {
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

    /// 任务文本取首个词为操作名，其余按空白切分为位置参数，替换模板里的 `{0}`、`{1}`。
    /// 模板里的 `{@}` 吃掉它之后剩下的全部参数，用于不逐条登记子命令。
    /// 模板没有占位符却带了参数时报错，不静默丢弃。
    pub(crate) fn argv(&self, text: &str) -> Result<Vec<String>, String> {
        let text = text.trim();
        let (name, args) = match text.split_once(char::is_whitespace) {
            Some((name, rest)) => (name, rest.split_whitespace().collect::<Vec<_>>()),
            None => (text, Vec::new()),
        };
        let template = self
            .operations
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("未登记的操作；可用：{}", self.names().join("、")))?;
        if args.iter().any(|arg| *arg == "--yes") {
            return Err("process 通道不允许自行确认（--yes）；确认由 Rumi 完成".into());
        }
        if template.iter().filter(|arg| *arg == REST_SLOT).count() > 1 {
            return Err(format!("操作 {name} 只能登记一个 {REST_SLOT}"));
        }
        let mut used = 0usize;
        let mut argv = Vec::with_capacity(template.len());
        for arg in template {
            if arg == REST_SLOT {
                argv.extend(args.iter().skip(used).map(|arg| (*arg).to_owned()));
                used = args.len();
                continue;
            }
            let (text, need) = expand_arg(arg, &args)?;
            used = used.max(need);
            argv.push(text);
        }
        if args.len() > used {
            return Err(if used == 0 {
                format!("操作 {name} 不接受参数")
            } else {
                format!("操作 {name} 只接受 {used} 个参数")
            });
        }
        Ok(argv)
    }

    pub(crate) async fn probe(&self, directory: &Path) -> Result<String, String> {
        let args = self
            .probe
            .as_deref()
            .ok_or("未配置 process.probe；未运行")?;
        self.run(directory, args).await
    }

    pub(crate) async fn run(&self, directory: &Path, args: &[String]) -> Result<String, String> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(args)
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env(crate::security::perm::TASK_ENV, "1")
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| format!("启动进程失败：{error}"))?;
        let _group = ProcessGroup(child.id());
        let mut stdout = child
            .stdout
            .take()
            .expect("piped process stdout")
            .take(MAX_OUTPUT + 1);
        tokio::time::timeout(TIMEOUT, async {
            let mut output = Vec::new();
            stdout
                .read_to_end(&mut output)
                .await
                .map_err(|error| format!("读取进程回执失败：{error}"))?;
            if output.len() as u64 > MAX_OUTPUT {
                return Err("进程回执超过 64 KiB".into());
            }
            let status = child
                .wait()
                .await
                .map_err(|error| format!("等待进程失败：{error}"))?;
            if !status.success() {
                return Err(format!(
                    "进程退出失败（{status}）；如有外部副作用，先核对再重试"
                ));
            }
            let text = String::from_utf8(output).map_err(|_| "进程回执不是 UTF-8")?;
            if text.trim().is_empty() {
                return Err("进程退出成功但没有回执".into());
            }
            Ok(text.trim().to_owned())
        })
        .await
        .map_err(|_| "进程超时；如有外部副作用，先核对再重试")?
    }
}

fn expand_arg(template: &str, args: &[&str]) -> Result<(String, usize), String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    let mut need = 0usize;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            return Err(format!("占位符缺少 }}：{template}"));
        };
        out.push_str(&rest[..open]);
        let slot = &rest[open + 1..open + close];
        let index: usize = slot
            .parse()
            .map_err(|_| format!("无效占位符 {{{slot}}}"))?;
        let value = args
            .get(index)
            .ok_or_else(|| format!("缺少第 {} 个参数", index + 1))?;
        out.push_str(value);
        need = need.max(index + 1);
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    Ok((out, need))
}

struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        crate::agent::llm::kill_pid(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(operations: &[(&str, &[&str])]) -> Process {
        Process {
            program: PathBuf::from("/bin/echo"),
            probe: None,
            operations: operations
                .iter()
                .map(|(name, args)| {
                    (
                        (*name).to_owned(),
                        args.iter().map(|arg| (*arg).to_owned()).collect(),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn argv_keeps_registered_operations_unchanged() {
        let process = process(&[("status", &["auth", "status"])]);
        assert_eq!(process.argv("status").unwrap(), ["auth", "status"]);
        assert_eq!(process.argv("  status  ").unwrap(), ["auth", "status"]);
    }

    #[test]
    fn argv_fills_positional_slots() {
        let process = process(&[("dm", &["chat", "+dm", "--to", "{0}", "--content", "hi {1}"])]);
        assert_eq!(
            process.argv("dm 张三 ping").unwrap(),
            ["chat", "+dm", "--to", "张三", "--content", "hi ping"]
        );
    }

    #[test]
    fn argv_rejects_extra_or_missing_arguments() {
        let process = process(&[
            ("status", &["auth", "status"]),
            ("dm", &["chat", "+dm", "{0}"]),
        ]);
        assert!(process.argv("status extra").unwrap_err().contains("不接受参数"));
        assert!(process.argv("dm").unwrap_err().contains("缺少第 1 个参数"));
        assert!(process.argv("dm 张三 李四").unwrap_err().contains("只接受 1 个参数"));
        assert!(process.argv("missing").unwrap_err().contains("未登记的操作"));
    }

    #[test]
    fn argv_expands_rest_slot_for_passthrough_commands() {
        let process = process(&[("dws", &["{@}"]), ("dm", &["chat", "+dm", "--to", "{0}", "{@}"])]);
        assert_eq!(
            process.argv("dws chat +dm --to 张三 --content hi").unwrap(),
            ["chat", "+dm", "--to", "张三", "--content", "hi"]
        );
        assert_eq!(process.argv("dws").unwrap(), Vec::<String>::new());
        assert!(process.argv("dm 张三 --yes").unwrap_err().contains("不允许自行确认"));
        assert_eq!(
            process.argv("dm 张三 补充说明").unwrap(),
            ["chat", "+dm", "--to", "张三", "补充说明"]
        );
        assert!(process.argv("dm").unwrap_err().contains("缺少第 1 个参数"));
    }

    #[test]
    fn argv_allows_only_one_rest_slot() {
        let process = process(&[("dup", &["{@}", "{@}"])]);
        assert!(process.argv("dup a b").unwrap_err().contains("只能登记一个"));
    }

    #[test]
    fn argv_rejects_malformed_slots() {
        let process = process(&[("bad", &["{x}"]), ("open", &["{0"])]);
        assert!(process.argv("bad").unwrap_err().contains("无效占位符"));
        assert!(process.argv("open").unwrap_err().contains("占位符缺少"));
    }
}
