//! 内置护栏（工具层，不靠提示词）：扫描范围 ＋ shell 治理。
//!
//! ① `search` / `list` 拒扫整个家目录（及其祖先 `/`、`/Users`）——会扫进 `~/Library` 里其它 App 的数据，
//!    macOS 逐个弹 TCC 授权框（`SystemPolicyAppDataDetailed`）。
//! ② 三者都吃 `~/.searchignore` 的「别全量搜」清单（每次调用现读，改文件立即生效；`RUMI_SEARCHIGNORE`
//!    可覆盖路径）：清单内的目录、家目录根不许被扫。`shell` 里对 `grep/egrep/fgrep/rg/ag/find/du`
//!    （含 `git grep`）解析路径操作数；没写路径就按有效 cwd（看 `cd` 与 `--cwd`）。命中就拒。
//! ③ `shell` 省略 `timeout_secs` 时默认 600 秒兜底（不是无限等；`RUMI_SHELL_TIMEOUT_SECS` 可覆盖）；
//!    每次调用追一行到 `~/.rumi/logs/shell.log`（时间／耗时／退出码／slow 标记／cwd／命令首行），
//!    被拒的也记（outcome=denied）。

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rig_core::completion::ToolAnnotations;
use rig_core::message::ToolName;
use rig_core::tool::{DynamicTool, Tool, ToolContext, ToolExecutionError, ToolOutput, Touches};
use rig_tools::workspace::Root;
use rig_tools::{List, ListArgs, Search, SearchArgs, Shell, ShellArgs};

/// `shell` 省略 `timeout_secs` 时的兜底时限（秒）；`RUMI_SHELL_TIMEOUT_SECS` 可覆盖。
const SHELL_TIMEOUT_SECS: u64 = 600;
/// 记进 `shell.log` 时标 `slow` 的阈值（毫秒）。
const SLOW_MS: u128 = 20_000;

fn home() -> Option<PathBuf> {
    std::env::var("HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// `resolved` 是不是家目录本身或它的祖先（`/`、`/Users` 这类会扫遍全盘）。
fn hits_home(resolved: &Path, home: Option<&Path>) -> bool {
    resolved == Path::new("/") || home.is_some_and(|h| resolved == h || h.starts_with(resolved))
}

// ── ~/.searchignore：「别全量搜」清单（只取这一段；「可以全量搜」那段不拦）──

#[derive(Debug, Clone, Default)]
struct Ignores { raw: Vec<String>, pats: Vec<Vec<String>> }

fn ignore_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RUMI_SEARCHIGNORE") { return Some(PathBuf::from(p)); }
    home().map(|h| h.join(".searchignore"))
}

/// 读一份清单：`## 别全量搜…` 开头的段生效，`#` 到行尾是注释，一行可写多个模式（空格分隔）；
/// `~` 展开成 home，`*` 组件内通配、`**` 跨组件、目录结尾的 `/` 可有可无。
fn load_ignores_from(path: &Path, home: Option<&Path>) -> Ignores {
    let mut ig = Ignores::default();
    let Ok(text) = std::fs::read_to_string(path) else { return ig };
    let home_s = home.map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    let mut on = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() { continue; }
        if let Some(rest) = line.strip_prefix("##") {
            on = rest.contains("别全量搜");
            continue;
        }
        if line.starts_with('#') { continue; }
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() || !on { continue; }
        for tok in line.split_whitespace() {
            let dir = tok.trim_end_matches('/');
            if dir.is_empty() { continue; }
            let expanded = if dir == "~" { home_s.clone() }
                else if let Some(rest) = dir.strip_prefix("~/") { format!("{home_s}/{rest}") }
                else { dir.to_string() };
            let pats: Vec<String> = expanded.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect();
            if pats.is_empty() { continue; }
            ig.raw.push(dir.to_string());
            ig.pats.push(pats);
        }
    }
    ig
}

fn load_ignores() -> Ignores {
    ignore_path().map(|p| load_ignores_from(&p, home().as_deref())).unwrap_or_default()
}

/// 组件内 `*` 通配（`?` 不当通配，够用且可预期）。
fn comp_match(pat: &str, name: &str) -> bool {
    fn go(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], s) || (!s.is_empty() && go(p, &s[1..])),
            (Some(c), Some(d)) if c == d => go(&p[1..], &s[1..]),
            _ => false,
        }
    }
    go(pat.as_bytes(), name.as_bytes())
}

/// 模式是否命中路径的某个前缀（走完模式＝命中了那一层目录；`**` 跨组件、`*` 组件内）。
fn pat_hits(pat: &[String], path: &[&str]) -> bool {
    if pat.is_empty() { return true; }
    if pat[0] == "**" { return pat_hits(&pat[1..], path) || (!path.is_empty() && pat_hits(pat, &path[1..])); }
    if path.is_empty() { return false; }
    comp_match(&pat[0], path[0]) && pat_hits(&pat[1..], &path[1..])
}

/// 命中的清单条目原文；没命中 `None`。
fn ignored_by(resolved: &Path, ig: &Ignores) -> Option<String> {
    let s = resolved.to_string_lossy().into_owned();
    let comps: Vec<&str> = s.split('/').filter(|c| !c.is_empty()).collect();
    ig.pats.iter().zip(ig.raw.iter()).find(|(p, _)| pat_hits(p, &comps)).map(|(_, raw)| raw.clone())
}

/// 这一个路径能不能被扫：家目录／祖先、或清单命中 → 拒（返回给模型看的原因）。
fn offending(resolved: &Path, home: Option<&Path>, ig: &Ignores) -> Option<String> {
    if hits_home(resolved, home) {
        return Some(format!(
            "拒绝扫描整个家目录（{}）：会扫进 ~/Library 等其它 App 的数据并触发 macOS 授权弹窗。请显式给 path（如 ~/.rumi、~/tmp 或具体目标目录/文件）。",
            resolved.display()));
    }
    if let Some(hit) = ignored_by(resolved, ig) {
        return Some(format!(
            "拒绝扫描 {}：落在 ~/.searchignore 的「别全量搜」清单里（{}）。给更具体的子目录，或先把该目录从清单里摘掉。",
            resolved.display(), hit));
    }
    None
}

/// 有效路径落在禁区就拒（`search`/`list` 的对象路径）。
fn guard(root: &Root, path: Option<&str>) -> Result<(), ToolExecutionError> {
    let resolved = root.resolve(path.unwrap_or("."));
    offending(&resolved, home().as_deref(), &load_ignores()).map_or(Ok(()), |m| Err(ToolExecutionError::invalid_args(m)))
}

// ── shell 命令的范围解析（扫全盘的程序族 ＋ 它扫的路径）──

fn is_scan_prog(name: &str) -> bool {
    matches!(name, "grep" | "egrep" | "fgrep" | "rg" | "ag" | "find" | "du")
}

/// 带值的短/长选项（取值会被当作下一个 token，不当路径）。
fn takes_value(tok: &str) -> bool {
    matches!(tok, "-e" | "--regexp" | "-f" | "--file" | "-m" | "--max-count" | "-A" | "-B" | "-C"
        | "-g" | "--glob" | "-t" | "--type" | "--include" | "--exclude" | "--exclude-dir" | "-d" | "--max-depth"
        | "--color" | "--colour")
}

/// 展开 `~`、按 cwd 解析、词法规范化（去 `.`／折叠 `..`，不碰磁盘）。
fn resolve_path(cwd: &Path, arg: &str, home: Option<&Path>) -> PathBuf {
    let raw = if arg == "~" {
        home.map(Path::to_path_buf).unwrap_or_else(|| cwd.to_path_buf())
    } else if let Some(rest) = arg.strip_prefix("~/") {
        home.map(|h| h.join(rest)).unwrap_or_else(|| cwd.join(rest))
    } else if arg.starts_with('/') {
        PathBuf::from(arg)
    } else {
        cwd.join(arg)
    };
    normalize(&raw)
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() { out.push("."); }
    out
}

/// 按 `;`／`&&`／`||`／`|`／换行切段（不解析引号，够认扫描族命令用）。
fn segments(command: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let cut = match bytes[i] {
            b';' | b'|' | b'\n' => 1,
            b'&' if i + 1 < bytes.len() && bytes[i + 1] == b'&' => 2,
            _ => { i += 1; continue; }
        };
        if i > start { out.push(command[start..i].trim()); }
        i += cut;
        start = i;
    }
    if start < bytes.len() { out.push(command[start..].trim()); }
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

/// 是不是 `VAR=value` 这种前缀赋值。
fn is_assignment(tok: &str) -> bool {
    if tok.starts_with('-') { return false; }
    match tok.split_once('=') {
        Some((k, _)) => !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.starts_with(|c: char| c.is_ascii_digit()),
        None => false,
    }
}

/// 命令里会扫到禁区的就给一句拒绝原因（给模型看），否则 `Ok(())`。
fn shell_scan_offenders(command: &str, base: &Path, home: Option<&Path>, ig: &Ignores) -> Result<(), String> {
    let mut cwd: PathBuf = normalize(base);
    for seg in segments(command) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        let mut i = 0usize;
        while i < toks.len() && (is_assignment(toks[i]) || matches!(toks[i], "nohup" | "time" | "command" | "env" | "exec" | "sudo")) { i += 1; }
        if i >= toks.len() { continue; }
        let prog = Path::new(toks[i]).file_name().and_then(|s| s.to_str()).unwrap_or(toks[i]).to_string();
        if prog == "cd" {
            let dir = toks.get(i + 1).copied().unwrap_or("~");
            cwd = resolve_path(&cwd, dir, home);
            continue;
        }
        let (prog, rest): (String, &[&str]) = if prog == "git" && toks.get(i + 1).copied() == Some("grep") {
            ("grep".to_string(), &toks[i + 2..])
        } else { (prog, &toks[i + 1..]) };
        if !is_scan_prog(&prog) { continue; }
        let recursive = matches!(prog.as_str(), "rg" | "ag")
            || rest.iter().any(|t| *t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && (t.contains('r') || t.contains('R'))));
        let mut explicit: Vec<&str> = Vec::new();
        let mut pattern_seen = false;
        let mut has_pattern_opt = false;
        let mut j = 0usize;
        while j < rest.len() {
            let t = rest[j];
            if t == "--" { explicit.extend(rest[j + 1..].iter().copied()); break; }
            if prog == "find" && t.starts_with('-') { break; }   // find 的表达式开始，后面不是路径
            if t.starts_with('-') {
                if matches!(t, "-e" | "--regexp" | "-f" | "--file") { has_pattern_opt = true; }
                j += if takes_value(t) { 2 } else { 1 };
                continue;
            }
            if matches!(prog.as_str(), "grep" | "rg" | "ag") && !pattern_seen && !has_pattern_opt {
                pattern_seen = true;                            // 第一个非选项 token 是模式
                j += 1;
                continue;
            }
            explicit.push(t);
            j += 1;
        }
        // 有效扫描起点：给了路径就那几个；没给——grep 只有带 -r/-R 才扫 cwd，rg/ag/find/du 默认扫 cwd
        let targets: Vec<PathBuf> = if !explicit.is_empty() {
            explicit.iter().map(|p| resolve_path(&cwd, p, home)).collect()
        } else if recursive || matches!(prog.as_str(), "find" | "du") {
            vec![cwd.clone()]
        } else {
            Vec::new()                                          // grep 无路径＝读 stdin，不拦
        };
        for t in targets {
            if let Some(msg) = offending(&t, home, ig) { return Err(msg); }
        }
    }
    Ok(())
}

// ── shell 默认时限 ＋ 逐次留痕 ──

fn shell_timeout_secs() -> u64 {
    std::env::var("RUMI_SHELL_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).filter(|v| *v > 0).unwrap_or(SHELL_TIMEOUT_SECS)
}

/// 从输出尾部认出 `[exit code N]`；没有就 `None`。
fn exit_code_of(output: &str) -> Option<i32> {
    let at = output.rfind("[exit code ")?;
    let rest = &output[at + "[exit code ".len()..];
    let end = rest.find(']')?;
    rest[..end].trim().parse().ok()
}

fn stamp_utc(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, m) = (rem / 3600, (rem % 3600) / 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mon <= 2 { y + 1 } else { y };
    format!("{y:04}-{mon:02}-{d:02} {h:02}:{m:02}Z")
}

/// 追一行到 `~/.rumi/logs/shell.log`（`paths.logs` 可改；失败静默：留痕不该影响命令本身）。
fn log_shell(command: &str, cwd: &Path, took: Duration, outcome: &str, code: Option<i32>) {
    let Some(logs) = crate::config::dir("logs", "logs") else { return };
    if std::fs::create_dir_all(&logs).is_err() { return; }
    let first = command.replace('\n', " / ");
    let head: String = first.chars().take(160).collect();
    let slow = if took.as_millis() >= SLOW_MS { " slow" } else { "" };
    let code = code.map_or("-".to_string(), |c| c.to_string());
    let home_s = std::env::var("HOME").ok().filter(|s| !s.is_empty());
    let line = format!("{} took={:.1}s code={} {}{} cwd={} cmd={}\n",
                       stamp_utc(SystemTime::now()), took.as_secs_f64(), code, outcome, slow,
                       crate::turn::redact_home(&cwd.to_string_lossy(), home_s.as_deref()), head);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(logs.join("shell.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `search` 的护栏版：参数、描述、footprint 同 [`Search`]，只在路径是家目录（或祖先）或命中
/// `~/.searchignore` 的「别全量搜」清单时拒绝。
#[derive(Clone, Debug)]
pub struct GuardedSearch(pub Search);

impl Tool for GuardedSearch {
    const NAME: &'static str = "search";
    type Args = SearchArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.0.description() }
    fn parameters(&self) -> serde_json::Value { self.0.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.0.annotations() }
    fn footprint(&self, args: &SearchArgs) -> Touches { self.0.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: SearchArgs) -> Result<String, ToolExecutionError> {
        guard(&self.0.root, args.path.as_deref())?;
        self.0.call(context, args).await
    }
}

/// `list` 的护栏版；与 [`GuardedSearch`] 同一规则。
#[derive(Clone, Debug)]
pub struct GuardedList(pub List);

impl Tool for GuardedList {
    const NAME: &'static str = "list";
    type Args = ListArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String { self.0.description() }
    fn parameters(&self) -> serde_json::Value { self.0.parameters() }
    fn annotations(&self) -> ToolAnnotations { self.0.annotations() }
    fn footprint(&self, args: &ListArgs) -> Touches { self.0.footprint(args) }

    async fn call(&self, context: &mut ToolContext, args: ListArgs) -> Result<String, ToolExecutionError> {
        guard(&self.0.root, args.path.as_deref())?;
        self.0.call(context, args).await
    }
}

/// `shell` 的护栏版（动态工具）：命令扫禁区就拒、`timeout_secs` 省略兜底 600 秒、逐次留痕；
/// 支持 `background: true` 起后台作业（返回作业号，由 `job_output`/`job_kill` 管）；执行前走确认。
pub(crate) fn shell_tool(shell: Shell, jobs: crate::jobs::Jobs, approval: Option<crate::approval::Approval>) -> DynamicTool {
    let ann = shell.annotations();
    let desc = format!(
        "{} 工具层治理：`timeout_secs` 省略时默认 {} 秒兜底（要长跑就显式给更大的值）；\
         对家目录根或 ~/.searchignore「别全量搜」清单内目录做 grep/rg/find/du 扫查会被拒（给具体目录）。\
         `background: true` 时立即返回作业号（如 p1），不等待、不受 timeout_secs 限制；\
         之后用 `job_output` 查输出/状态、`job_kill` 停掉，前台命令照旧同步返回。",
        shell.description(), shell_timeout_secs());
    DynamicTool::new(
        ToolName::new("shell").expect("合法工具名"),
        desc,
        serde_json::json!({"type":"object","properties":{
            "command":{"type":"string","description":"要执行的命令行（sh -c）"},
            "timeout_secs":{"type":"integer","minimum":1,"description":"前台命令超时秒数；省略默认 600"},
            "cwd":{"type":"string","description":"相对工作目录的运行目录"},
            "background":{"type":"boolean","description":"true＝转到后台跑，立刻返回作业号"}
        },"required":["command"],"additionalProperties":false}),
        move |args| {
            let shell = shell.clone();
            let jobs = jobs.clone();
            let approval = approval.clone();
            Box::pin(async move {
                let command = args.get("command").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
                if command.trim().is_empty() { return Err(ToolExecutionError::invalid_args("缺 command")); }
                let cwd_arg = args.get("cwd").and_then(serde_json::Value::as_str).map(str::to_string);
                let timeout = args.get("timeout_secs").and_then(serde_json::Value::as_u64);
                if timeout == Some(0) { return Err(ToolExecutionError::invalid_args("timeout_secs 至少 1；要后台长跑就设 background: true")); }
                let background = args.get("background").and_then(serde_json::Value::as_bool).unwrap_or(false);
                let started = Instant::now();
                let base = match (&shell.launcher.cwd, cwd_arg.as_deref()) {
                    (Some(cwd), Some(dir)) => resolve_path(cwd, dir, home().as_deref()),
                    (Some(cwd), None) => normalize(cwd),
                    (None, Some(dir)) => resolve_path(Path::new("."), dir, home().as_deref()),
                    (None, None) => normalize(Path::new(".")),
                };
                if let Err(msg) = shell_scan_offenders(&command, &base, home().as_deref(), &load_ignores()) {
                    log_shell(&command, &base, started.elapsed(), "denied", None);
                    return Err(ToolExecutionError::invalid_args(msg));
                }
                if let Some(a) = &approval
                    && let Err(e) = a.ask("允许执行 shell？", &command).await
                {
                    log_shell(&command, &base, started.elapsed(), "denied", None);
                    return Err(e);
                }
                if background {
                    let id = jobs.start(&command, &base);
                    log_shell(&command, &base, started.elapsed(), "bg", None);
                    return Ok(ToolOutput::text(format!("{id} 已在后台启动：{command}\n用 job_output（id={id}）查输出与状态，job_kill 停掉。")));
                }
                let mut shell_args = ShellArgs { command: command.clone(), timeout_secs: timeout, cwd: cwd_arg };
                if shell_args.timeout_secs.is_none() { shell_args.timeout_secs = Some(shell_timeout_secs()); }
                let mut ctx = ToolContext::new();
                let out = shell.call(&mut ctx, shell_args).await;
                let code = out.as_ref().ok().and_then(|s| exit_code_of(s));
                log_shell(&command, &base, started.elapsed(), if out.is_ok() { "ok" } else { "err" }, code);
                out.map(ToolOutput::text)
            })
        },
    ).with_annotations(ann)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn home_dir() -> PathBuf { PathBuf::from("/Users/briefguo") }

    fn ignores(body: &str) -> Ignores {
        let dir = std::env::temp_dir().join(format!("rumi-searchignore-{}-{}", std::process::id(),
                                                    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".searchignore");
        std::fs::write(&p, body).unwrap();
        let ig = load_ignores_from(&p, Some(&home_dir()));
        let _ = std::fs::remove_dir_all(&dir);
        ig
    }

    const SAMPLE: &str = "\
# 注释
## 别全量搜（大）
~/Library/     # 应用与系统缓存
~/Documents/GitHub/rumi/target/
**/target/  **/node_modules/
~/.rumi-review-archive.*/
~/tmp/rumi-pack-*/

## 可以全量搜（小）
~/.rumi/executors/
";

    #[test]
    fn hits_home_covers_home_and_ancestors_not_subdirs() {
        let home = home_dir();
        assert!(hits_home(&home, Some(&home)), "家目录本身");
        assert!(hits_home(Path::new("/"), Some(&home)), "根目录会扫遍全盘");
        assert!(hits_home(Path::new("/Users"), Some(&home)), "家目录的父目录");
        assert!(!hits_home(&home.join(".rumi"), Some(&home)), "家目录下的子目录是可以的");
        assert!(!hits_home(&home.join("tmp"), Some(&home)));
        assert!(!hits_home(Path::new("/tmp"), Some(&home)), "家目录外");
        assert!(!hits_home(&home, None), "无 HOME 不拦");
    }

    #[test]
    fn ignore_list_takes_only_the_dont_scan_section() {
        let ig = ignores(SAMPLE);
        let hit = |p: &str| ignored_by(Path::new(p), &ig).is_some();
        assert!(hit("/Users/briefguo/Library"), "清单一行的前缀命中");
        assert!(hit("/Users/briefguo/Library/Application Support/X"));
        assert!(hit("/Users/briefguo/Documents/GitHub/rumi/target/debug"), "绝对路径条目");
        assert!(hit("/Users/briefguo/other/target/debug"), "**/target 跨组件命中");
        assert!(hit("/Users/briefguo/code/node_modules/x"));
        assert!(hit("/Users/briefguo/.rumi-review-archive.abc123/log"), "组件内 * 通配");
        assert!(hit("/Users/briefguo/tmp/rumi-pack-20261231/rumi"), "~/tmp/rumi-pack-*/");
        assert!(!hit("/Users/briefguo/.rumi/executors"), "「可以全量搜」段不拦");
        assert!(!hit("/Users/briefguo/tmp"), "只有清单里的子目录被拦，父目录不拦");
        assert!(!hit("/Users/briefguo/Documents/GitHub/rumi/src"));
    }

    #[test]
    fn offending_names_home_and_ignore_list() {
        let ig = ignores(SAMPLE);
        let home = home_dir();
        assert!(offending(&home, Some(&home), &ig).unwrap().contains("家目录"), "家目录根给的理由是整家目录");
        let msg = offending(Path::new("/Users/briefguo/Library/Caches"), Some(&home), &ig).unwrap();
        assert!(msg.contains("~/.searchignore") && msg.contains("~/Library"), "命中清单要指出是哪条：{msg}");
        assert!(offending(Path::new("/Users/briefguo/.rumi/executors"), Some(&home), &ig).is_none());
    }

    #[test]
    fn shell_scan_commands_are_judged_by_where_they_scan() {
        let ig = ignores(SAMPLE);
        let h = home_dir();
        let home = Some(h.as_path());
        let base = home_dir();
        let deny = |cmd: &str| shell_scan_offenders(cmd, &base, home, &ig);
        // 拒：扫家目录根 / 清单内目录（显式路径）
        assert!(deny("du -sh ~/Library/Caches").is_err());
        assert!(deny("find ~ -name '*.log'").is_err());
        assert!(deny("grep -rn TODO /Users/briefguo/Library").is_err());
        assert!(deny("rg 'fn main' ~/Documents/GitHub/rumi/target/debug").is_err());
        assert!(deny("git grep foo ~/x/target").is_err());
        // 拒：没写路径，但 cwd（或 cd 之后）是禁区
        assert!(deny("grep -rn pattern").is_err(), "grep -r 不给路径＝扫 cwd，而 cwd 是家目录根");
        assert!(deny("find . -name x").is_err());
        assert!(deny("cd ~/Library && grep -rn cache").is_err(), "cd 之后按新 cwd 判");
        // 放行：具体子目录 / 没带 -r 的 grep / 管道读 stdin
        assert!(deny("grep -rn 拆分 ~/.rumi/executors/dws").is_ok());
        assert!(deny("rg 'fn main' ~/Documents/GitHub/rumi/src").is_ok());
        assert!(deny("du -sh ~/.rumi").is_ok());
        assert!(deny("find ~/.rumi/executors -name '*.py'").is_ok());
        assert!(deny("cat ~/tmp/a.md | grep 通知").is_ok(), "管道 grep 读 stdin");
        assert!(deny("echo hi").is_ok());
        assert!(deny("cargo test --manifest-path ~/Documents/GitHub/rumi/Cargo.toml").is_ok(), "非扫描族不管");
    }

    #[test]
    fn shell_log_line_and_exit_code() {
        assert_eq!(exit_code_of("output...\n[exit code 0]"), Some(0));
        assert_eq!(exit_code_of("[exit code 2]"), Some(2));
        assert_eq!(exit_code_of("no code"), None);
        let t = stamp_utc(UNIX_EPOCH + Duration::from_secs(1_798_771_790));   // 2027-01-01 10:49:50 UTC?
        assert!(t.starts_with("2027-01-01 "), "{t}");
        assert_eq!(stamp_utc(UNIX_EPOCH), "1970-01-01 00:00Z");
    }
}
