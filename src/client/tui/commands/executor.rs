use std::fs::{self, DirBuilder};
use std::path::Path;

const USAGE: &str = "用法：/executor new <id> [职责]";
const ADAPTER: &str = "\
from executor import ExecutionError

EXECUTOR_API = 1


async def execute(task, report):
    raise ExecutionError(\"Adapter not implemented; no action taken.\")
";

pub(super) fn create(data: &Path, arg: &str) -> Result<String, String> {
    let args = arg.trim().strip_prefix("new").ok_or(USAGE)?;
    if !args.starts_with(char::is_whitespace) {
        return Err(USAGE.into());
    }
    let (id, duty) = args
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((args.trim(), ""));
    if !rumi_core::protocol::valid_name(id)
        || !id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(
            "执行器 ID 须为 1–24 个小写字母、数字或连字符，以字母或数字开头，不能用保留名".into(),
        );
    }
    if crate::agent::tools::executor::is_defined_executor(data, id)
        || crate::agent::tools::executor::is_archived_name(data, id)
    {
        return Err(format!("执行器 {id} 已登记，未覆盖"));
    }

    let parent = data.join("executors");
    fs::create_dir_all(&parent)
        .map_err(|error| format!("无法创建 {}：{error}", parent.display()))?;
    let dir = parent.join(id);
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            format!("executors/{id} 已存在，未覆盖")
        } else {
            format!("无法创建 {}：{error}", dir.display())
        }
    })?;
    let manifest = format!(
        "{{\n  \"id\": \"{id}\",\n  \"adapter\": \"adapter.py\",\n  \"duty\": \"duty.md\"\n}}\n"
    );
    let duty = format!("# {id}\n\n{}\n", duty.trim());
    for (name, body) in [
        ("executor.json", manifest.as_str()),
        ("adapter.py", ADAPTER),
        ("duty.md", duty.as_str()),
    ] {
        use std::io::Write;
        fs::File::create_new(dir.join(name))
            .and_then(|mut file| file.write_all(body.as_bytes()))
            .map_err(|error| format!("写入 executors/{id}/{name} 失败：{error}；实例未就绪"))?;
    }
    Ok(format!(
        "已生成 executors/{id}；实现 adapter.py 后再验证，尚未启动"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaffolds_each_requested_instance_without_running_or_overwriting_it() {
        let data =
            std::env::temp_dir().join(format!("rumi-executor-{}", rumi_core::protocol::nid()));
        for id in ["aide", "copilot", "dws", "figma", "chrome", "cron"] {
            create(&data, &format!("new {id} 合成验证")).unwrap();
            let root = data.join("executors").join(id);
            let manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(root.join("executor.json")).unwrap()).unwrap();
            assert_eq!(manifest["id"], id);
            assert!(fs::read_to_string(root.join("adapter.py"))
                .unwrap()
                .contains("raise ExecutionError"));
            assert!(create(&data, &format!("new {id} 不应覆盖")).is_err());
            assert!(fs::read_to_string(root.join("duty.md"))
                .unwrap()
                .contains("合成验证"));
            assert!(!root.join("hub.token").exists());
            assert!(!root.join("state").exists());
            for name in ["executor.json", "adapter.py", "duty.md"] {
                fs::remove_file(root.join(name)).unwrap();
            }
            fs::remove_dir(root).unwrap();
        }
        for arg in ["new", "new ../aide", "new llm", "new AIDE", "new -bad"] {
            assert!(create(&data, arg).is_err(), "{arg}");
        }
        fs::remove_dir(data.join("executors")).unwrap();
        fs::remove_dir(data).unwrap();
    }
}
