//! 本机技能（`SKILL.md`）的发现与按需读取。
//!
//! 技能是外部投放的数据：一个目录一篇 `SKILL.md`（YAML frontmatter 的 name/description
//! 加正文），可带 references 分册。内核只发现目录、把名字与适用场景注入开场提示，
//! 正文和分册由 `rumi_skill` 命中后现读，不常驻上下文，也不在内核固化产品语义。
//! frontmatter 可选 `scope:`（与规则笔记同口径）只收窄开场清单，不改可读范围。
//! 根目录两处：`{data}/skills`（本机自有，同名覆盖共享）与 `~/.agents/skills`（跨 agent 共享）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const HEADER: &str = crate::prompts::system::SKILLS_HEADER;
const HINT: &str = crate::prompts::system::SKILLS_HINT;
const SKILL_FILE: &str = "SKILL.md";
/// 清单块字节上限：描述是常驻上下文，超出就只列前几条，其余用 rumi_skill 列全。
const BLOCK_MAX_BYTES: usize = 16 * 1024;
/// 单次读取上限：超限拒读并提示改读更小的分册，不静默截断正文。
pub(crate) const MAX_READ_BYTES: u64 = 256 * 1024;
const MAX_LISTED_FILES: usize = 200;

pub(crate) struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
    /// frontmatter `scope:` 的执行器集合；空＝对所有执行器可见。
    scope: Vec<String>,
}

impl Skill {
    /// 与规则笔记同一套 scope 口径：`global` 对所有执行器生效，其余须命中本轮执行器。
    /// 技能是外部投放的数据，没声明 scope 时保持原样全列，不因新字段消失。
    fn admits(&self, wanted: &[String]) -> bool {
        self.scope.is_empty()
            || self
                .scope
                .iter()
                .any(|one| one == "global" || wanted.contains(one))
    }
}

/// 开场提示里的技能清单；没发现技能时返回空串。
/// `scope` 是本轮执行器范围，只收窄清单，不改 `rumi_skill` 的可读范围。
pub(crate) fn preamble_block(scope: &str) -> String {
    preamble_block_in(&roots(), scope)
}

fn preamble_block_in(roots: &[PathBuf], scope: &str) -> String {
    let all = discover_in(roots);
    if all.is_empty() {
        return String::new();
    }
    let wanted = crate::agent::rule_notes::scope_set(scope);
    let mut text = format!("{HEADER}{HINT}");
    let mut listed = 0;
    for skill in all.iter().filter(|skill| skill.admits(&wanted)) {
        let line = if skill.description.is_empty() {
            format!("- {}\n", skill.name)
        } else {
            format!("- {}：{}\n", skill.name, skill.description)
        };
        if text.len() + line.len() > BLOCK_MAX_BYTES {
            break;
        }
        text.push_str(&line);
        listed += 1;
    }
    if listed < all.len() {
        text.push_str(&format!(
            "（另有 {} 个技能未列出，rumi_skill 不带 skill 参数可列全）\n",
            all.len() - listed
        ));
    }
    text
}

pub(crate) fn discover() -> Vec<Skill> {
    discover_in(&roots())
}

pub(crate) fn find(name: &str) -> Option<Skill> {
    let name = name.trim();
    discover().into_iter().find(|skill| {
        skill.name == name
            || skill
                .dir
                .file_name()
                .is_some_and(|dir| dir.to_string_lossy() == name)
    })
}

fn roots() -> Vec<PathBuf> {
    let mut roots = vec![crate::data_dir_or_default().join("skills")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".agents").join("skills"));
    }
    roots
}

/// 按根顺序收技能，同名先到先留（本机自有覆盖共享），最后按名排序保证同输入同输出。
fn discover_in(roots: &[PathBuf]) -> Vec<Skill> {
    let mut out: Vec<Skill> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(text) = std::fs::read_to_string(dir.join(SKILL_FILE)) else {
                continue;
            };
            let (fields, _) = frontmatter(&text);
            let name = fields
                .get("name")
                .filter(|value| !value.is_empty())
                .cloned()
                .or_else(|| {
                    dir.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            if name.is_empty() || out.iter().any(|skill| skill.name == name) {
                continue;
            }
            let description = fields.get("description").cloned().unwrap_or_default();
            let scope = fields
                .get("scope")
                .map(|value| crate::agent::rule_notes::scope_set(value))
                .unwrap_or_default();
            out.push(Skill {
                name,
                description,
                dir,
                scope,
            });
        }
    }
    out.sort_by(|left, right| left.name.cmp(&right.name));
    out
}

/// 读技能目录内的一篇文件；`rel` 为空读 `SKILL.md`。
/// 目录外路径与符号链接逃逸都拒（canonicalize 后核对仍在目录内）。
pub(crate) fn read_file(dir: &Path, rel: &str) -> Result<String, String> {
    let rel = rel.trim();
    let rel = if rel.is_empty() { SKILL_FILE } else { rel };
    if Path::new(rel).is_absolute() {
        return Err("path 只能是技能目录内的相对路径".into());
    }
    let base = dir
        .canonicalize()
        .map_err(|error| format!("技能目录不可读：{error}"))?;
    let target = base
        .join(rel)
        .canonicalize()
        .map_err(|_| format!("技能目录内没有 {rel}"))?;
    if !target.starts_with(&base) {
        return Err(format!("{rel} 越出技能目录"));
    }
    let size = std::fs::metadata(&target)
        .map_err(|error| format!("读不到 {rel}：{error}"))?
        .len();
    if size > MAX_READ_BYTES {
        return Err(format!(
            "{rel} 有 {size} 字节，超过单次上限 {MAX_READ_BYTES}；改读更小的分册"
        ));
    }
    std::fs::read_to_string(&target).map_err(|error| format!("读 {rel} 失败：{error}"))
}

/// 技能自带的分册清单（相对路径，不含 `SKILL.md`）与总篇数；不跟随符号链接目录。
pub(crate) fn files(dir: &Path) -> (Vec<String>, usize) {
    let mut listed = Vec::new();
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(dir) else {
                continue;
            };
            let rel = rel.to_string_lossy().into_owned();
            if rel == SKILL_FILE {
                continue;
            }
            total += 1;
            if listed.len() < MAX_LISTED_FILES {
                listed.push(rel);
            }
        }
    }
    listed.sort();
    (listed, total)
}

pub(crate) fn body(text: &str) -> &str {
    frontmatter(text).1
}

/// 只取 frontmatter 的顶层标量：`SKILL.md` 的 description 常用 `>`／`|` 折叠块，
/// 续行是缩进行；嵌套字段（metadata 等）不进清单。
fn frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
    let Some(rest) = content.strip_prefix("---\n") else {
        return (BTreeMap::new(), content);
    };
    let Some(end) = rest.find("\n---") else {
        return (BTreeMap::new(), content);
    };
    let body = rest[end + 4..].trim_start_matches(['\r', '\n']);
    let mut fields = BTreeMap::new();
    let mut lines = rest[..end].lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let value = if value.is_empty()
            || matches!(value, ">" | "|" | ">-" | "|-" | ">+" | "|+")
        {
            block_scalar(value, &mut lines)
        } else {
            unquote(value).to_string()
        };
        fields.insert(key.trim().to_ascii_lowercase(), value);
    }
    (fields, body)
}

fn block_scalar(indicator: &str, lines: &mut std::iter::Peekable<std::str::Lines<'_>>) -> String {
    let mut parts = Vec::new();
    while let Some(next) = lines.peek() {
        if next.trim().is_empty() {
            lines.next();
            continue;
        }
        if !next.starts_with([' ', '\t']) {
            break;
        }
        parts.push(next.trim());
        lines.next();
    }
    parts.join(if indicator.starts_with('|') { "\n" } else { " " })
}

fn unquote(value: &str) -> &str {
    let quoted = value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')));
    if quoted {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, dir: &str, text: &str) -> PathBuf {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(SKILL_FILE), text).unwrap();
        path
    }

    #[test]
    fn folded_description_and_nested_fields_are_read_from_frontmatter() {
        let text = "---\nname: demo\ndescription: >\n  第一行\n  第二行\nmetadata:\n  category: product\n  name: 覆盖不了顶层\n---\n\n# 正文\n";
        let (fields, body) = frontmatter(text);
        assert_eq!(fields.get("name").unwrap(), "demo");
        assert_eq!(fields.get("description").unwrap(), "第一行 第二行");
        assert_eq!(fields.get("category"), None);
        assert_eq!(body, "# 正文\n");
        let literal = "---\ndescription: |\n  甲\n  乙\n---\n正文";
        assert_eq!(frontmatter(literal).0.get("description").unwrap(), "甲\n乙");
        let plain = "---\nname: \"quoted\"\ndescription: 一句话\n---\n正文";
        let (fields, body) = frontmatter(plain);
        assert_eq!(fields.get("name").unwrap(), "quoted");
        assert_eq!(fields.get("description").unwrap(), "一句话");
        assert_eq!(body, "正文");
        assert_eq!(frontmatter("没有 frontmatter").1, "没有 frontmatter");
    }

    #[test]
    fn local_root_overrides_shared_name_and_missing_frontmatter_falls_back_to_dir() {
        let base = std::env::temp_dir().join(format!("rumi-skills-{}", std::process::id()));
        let local = base.join("local");
        let shared = base.join("shared");
        write_skill(&local, "demo", "---\nname: demo\ndescription: 本机\n---\n本机正文");
        write_skill(&shared, "demo", "---\nname: demo\ndescription: 共享\n---\n共享正文");
        write_skill(&shared, "bare", "# 没有 frontmatter");
        let found = discover_in(&[local.clone(), shared.clone()]);
        let names: Vec<&str> = found.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["bare", "demo"]);
        let demo = found.iter().find(|skill| skill.name == "demo").unwrap();
        assert_eq!(demo.description, "本机");
        assert!(demo.dir.starts_with(&local));
        assert_eq!(
            read_file(&demo.dir, "").unwrap(),
            "---\nname: demo\ndescription: 本机\n---\n本机正文"
        );
        assert_eq!(body(&read_file(&demo.dir, "").unwrap()), "本机正文");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn preamble_lists_names_and_descriptions_and_caps_the_block() {
        let base = std::env::temp_dir().join(format!("rumi-skill-block-{}", std::process::id()));
        let root = base.join("skills");
        assert_eq!(preamble_block_in(&[root.clone()], ""), "");
        write_skill(&root, "demo", "---\nname: demo\ndescription: 适用场景\n---\n正文");
        let block = preamble_block_in(&[root.clone()], "");
        assert!(block.starts_with(HEADER));
        assert!(block.contains(HINT));
        assert!(block.contains("- demo：适用场景\n"));
        let head = format!("{HEADER}{HINT}").len();
        let fill = BLOCK_MAX_BYTES - 5 - head - "- aaa：\n".len();
        write_skill(
            &root,
            "aaa",
            &format!("---\nname: aaa\ndescription: {}\n---\n正文", "x".repeat(fill)),
        );
        let capped = preamble_block_in(&[root], "");
        assert!(capped.len() <= BLOCK_MAX_BYTES + 200, "{}", capped.len());
        assert!(capped.contains("- aaa："));
        assert!(capped.contains("另有 1 个技能未列出"));
        assert!(!capped.contains("- demo："));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// `scope:` 只收窄开场清单：命中的执行器才驮这条描述，未列出的仍点名可列全，
    /// 且 `discover`/`find` 不受影响——发现与注入分离，能力不因 scope 丢失。
    #[test]
    fn scope_narrows_the_preamble_without_hiding_skills_from_reading() {
        let base = std::env::temp_dir().join(format!("rumi-skill-scope-{}", std::process::id()));
        let root = base.join("skills");
        write_skill(&root, "any", "---\nname: any\ndescription: 无 scope\n---\n正文");
        write_skill(
            &root,
            "dingtalk-chat",
            "---\nname: dingtalk-chat\ndescription: 钉钉\nscope: dws\n---\n正文",
        );
        write_skill(
            &root,
            "shared",
            "---\nname: shared\ndescription: 全局\nscope: worker-a, global\n---\n正文",
        );
        let roots = [root.clone()];
        let mac = preamble_block_in(&roots, "mac");
        assert!(mac.contains("- any：") && mac.contains("- shared："));
        assert!(!mac.contains("dingtalk-chat"), "{mac}");
        assert!(mac.contains("另有 1 个技能未列出"), "{mac}");
        let dws = preamble_block_in(&roots, "dws");
        assert!(dws.contains("- dingtalk-chat：钉钉"));
        assert!(!dws.contains("另有"), "{dws}");
        // 多值 scope 与大小写/空白归一，与规则笔记同口径。
        assert!(preamble_block_in(&roots, " Worker-A ,mac ").contains("- shared："));
        // 全被过滤时仍留清单头与「可列全」提示，不把能力藏死。
        write_skill(
            &root,
            "any",
            "---\nname: any\ndescription: 无 scope\nscope: dws\n---\n正文",
        );
        let none = preamble_block_in(&roots, "mac");
        assert!(
            none.starts_with(HEADER) && none.contains("另有 2 个技能未列出"),
            "{none}"
        );
        // 读取侧不受 scope 影响。
        let found = discover_in(&roots);
        assert_eq!(found.len(), 3);
        assert!(found.iter().any(|skill| skill.name == "dingtalk-chat"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn reference_reads_stay_inside_the_skill_directory() {
        let base = std::env::temp_dir().join(format!("rumi-skill-refs-{}", std::process::id()));
        let dir = write_skill(&base, "demo", "---\nname: demo\n---\n正文");
        std::fs::create_dir_all(dir.join("references")).unwrap();
        std::fs::write(dir.join("references/routing.md"), "分册正文").unwrap();
        std::fs::write(base.join("outside.md"), "目录外").unwrap();
        assert_eq!(read_file(&dir, "references/routing.md").unwrap(), "分册正文");
        assert!(read_file(&dir, "../outside.md").is_err());
        assert!(read_file(&dir, &base.join("outside.md").display().to_string()).is_err());
        assert!(read_file(&dir, "references/missing.md").is_err());
        let (files, total) = files(&dir);
        assert_eq!(files, ["references/routing.md"]);
        assert_eq!(total, 1);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
