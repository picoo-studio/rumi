use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rig_core::completion::ToolAnnotations;
use rig_core::tool::{Scope, Tool, ToolContext, ToolExecutionError, Touches};
use rig_tools::workspace::Root;
use rig_tools::FilesListed;
use serde::Deserialize;
use serde_json::{json, Value};

mod guard;

const NOISE_DIRS: [&str; 12] = [
    ".git",
    "target",
    "cargo-target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    "coverage",
    ".next",
    ".cache",
];

const DEFAULT_DEPTH: usize = 1;
const MAX_DEPTH: usize = 5;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 500;

#[derive(Clone, Debug, Default)]
pub(super) struct Search {
    pub(crate) root: Root,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TreeArgs {
    path: Option<String>,
    depth: Option<usize>,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    hidden: bool,
    glob: Option<String>,
}

struct Listing {
    args: TreeArgs,
    root: PathBuf,
    limit: usize,
    skip: usize,
    deadline: Instant,
    entries: Vec<String>,
}

impl Tool for Search {
    const NAME: &'static str = "search";
    type Args = Value;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "{} Set tree=true instead of pattern/files for a bounded directory tree.",
            rig_tools::Search::default().description()
        )
    }

    fn parameters(&self) -> Value {
        let mut schema = rig_tools::Search::default().parameters();
        schema
            .as_object_mut()
            .expect("search schema is an object")
            .remove("required");
        let fields = schema["properties"]
            .as_object_mut()
            .expect("search schema defines properties");
        fields.extend([
            ("tree".into(), json!({"type":"boolean","description":"目录树模式，不传 pattern 或 files；跳过 .git、target 等噪声目录"})),
            ("depth".into(), json!({"type":"integer","minimum":1,"description":format!("仅目录树：深度，默认 {DEFAULT_DEPTH}，最多 {MAX_DEPTH}")})),
            ("limit".into(), json!({"type":"integer","minimum":1,"description":format!("仅目录树：条数，默认 {DEFAULT_LIMIT}，最多 {MAX_LIMIT}")})),
            ("offset".into(), json!({"type":"integer","minimum":0,"description":"仅目录树：续读传上次的 next_offset"})),
        ]);
        if let Some(pattern) = fields.get_mut("pattern") {
            pattern["description"] =
                json!("正文或文件搜索必填；files=true 且 pattern 为空时列文件；tree=true 时不传");
        }
        schema
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
            .with_read_only(true)
            .with_open_world(false)
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        let path = args["path"].as_str().unwrap_or(".");
        Touches::Reads(Scope::Paths(vec![self.root.resolve(path)]))
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        mut args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let tree = match args.as_object_mut().and_then(|args| args.remove("tree")) {
            None => false,
            Some(Value::Bool(tree)) => tree,
            Some(_) => return Err(ToolExecutionError::invalid_args("tree 须为布尔值")),
        };
        if tree {
            let args = serde_json::from_value(args).map_err(|error| {
                ToolExecutionError::invalid_args(format!("search 目录树参数无效：{error}"))
            })?;
            return self.tree(context, args).await;
        }
        let args: rig_tools::SearchArgs = serde_json::from_value(args).map_err(|error| {
            ToolExecutionError::invalid_args(format!("search 参数无效：{error}"))
        })?;
        refuse_broad_root(&self.root.place(args.path.as_deref().unwrap_or("."))?)?;
        rig_tools::Search {
            root: Root {
                workspace: Arc::new(guard::Bounded::new(
                    self.root.workspace.clone(),
                    guard::SEARCH_TIMEOUT,
                )),
                ..self.root.clone()
            },
        }
        .call(context, args)
        .await
    }
}

impl Search {
    async fn tree(
        &self,
        context: &mut ToolContext,
        args: TreeArgs,
    ) -> Result<String, ToolExecutionError> {
        let depth = args.depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH);
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        if depth == 0 {
            return Err(ToolExecutionError::invalid_args("depth 必须至少为 1"));
        }
        if limit == 0 {
            return Err(ToolExecutionError::invalid_args("limit 必须至少为 1"));
        }
        let root = self.root.place(args.path.as_deref().unwrap_or("."))?;
        refuse_broad_root(&root)?;
        let offset = args.offset;
        let mut listing = Listing {
            args,
            root: root.clone(),
            limit: limit + 1,
            skip: offset,
            deadline: Instant::now() + guard::SEARCH_TIMEOUT,
            entries: Vec::new(),
        };
        let mut entries = rig_tools::blocking(move || {
            listing.collect(depth)?;
            Ok(listing.entries)
        })
        .await?;
        let next_offset = (entries.len() > limit).then(|| offset + limit);
        entries.truncate(limit);
        let text = render_output(&entries, next_offset);
        context.insert_result(FilesListed {
            root: root.to_string_lossy().into_owned(),
            entries,
        })?;
        Ok(text)
    }
}

impl Listing {
    fn collect(&mut self, depth: usize) -> Result<(), ToolExecutionError> {
        let root = self.root.clone();
        let kind = fs::symlink_metadata(&root).map_err(|error| map_io(&root, error))?;
        if !kind.is_dir() {
            return Err(ToolExecutionError::invalid_args(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        let depth = if root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_noise_dir_name)
        {
            1
        } else {
            depth
        };
        self.walk(&root, Path::new(""), depth)
    }

    fn walk(
        &mut self,
        dir: &Path,
        relative: &Path,
        depth: usize,
    ) -> Result<(), ToolExecutionError> {
        let mut entries = Vec::new();
        if Instant::now() >= self.deadline {
            return Err(ToolExecutionError::other(guard::TIMEOUT_HINT));
        }
        for entry in fs::read_dir(dir).map_err(|error| map_io(dir, error))? {
            let entry = entry.map_err(|error| map_io(dir, error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !self.args.hidden && name.starts_with('.') {
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|error| map_io(&entry.path(), error))?;
            entries.push((name, kind.is_dir(), entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, is_dir, path) in entries {
            if self.entries.len() == self.limit {
                break;
            }
            let relative = relative.join(&name);
            let shown = relative.to_string_lossy().replace('\\', "/");
            if self
                .args
                .glob
                .as_deref()
                .is_none_or(|p| p.is_empty() || glob_match(p, &shown, &name))
            {
                if self.skip > 0 {
                    self.skip -= 1;
                } else {
                    self.entries
                        .push(if is_dir { format!("{shown}/") } else { shown });
                }
            }
            if self.entries.len() < self.limit && depth > 1 && is_dir && !is_noise_dir_name(&name) {
                self.walk(&path, &relative, depth - 1)?;
            }
        }
        Ok(())
    }
}

/// 家目录、数据目录及其祖先不查：整棵树扫一遍就是几十秒到上百秒。
fn refuse_broad_root(root: &Path) -> Result<(), ToolExecutionError> {
    let canonical = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let home = std::env::var_os("HOME").map(PathBuf::from).map(canonical);
    let data = crate::data_dir().map(Path::to_path_buf).map(canonical);
    if !guard::too_broad(root, home.as_deref(), data.as_deref()) {
        return Ok(());
    }
    Err(ToolExecutionError::refused(format!(
        "拒绝扫描 {}：范围过宽（覆盖家目录或数据目录）。请把 path 指到具体项目目录，或用 glob 限定；不要原样重试。",
        root.display()
    )))
}

fn map_io(path: &Path, error: io::Error) -> ToolExecutionError {
    let message = format!("{}: {error}", path.display());
    match error.kind() {
        io::ErrorKind::NotFound => ToolExecutionError::not_found(message),
        io::ErrorKind::PermissionDenied => ToolExecutionError::permission_denied(message),
        io::ErrorKind::InvalidInput => ToolExecutionError::invalid_args(message),
        _ => ToolExecutionError::other(message),
    }
}

fn render_output(entries: &[String], next_offset: Option<usize>) -> String {
    let mut text = String::new();
    if entries.is_empty() {
        text.push_str("No files.\n");
    } else {
        for entry in entries {
            text.push_str(entry);
            text.push('\n');
        }
    }
    if let Some(next_offset) = next_offset {
        text.push_str(&format!("还有结果；续读 next_offset: {next_offset}\n"));
    }
    text
}

fn is_noise_dir_name(name: &str) -> bool {
    NOISE_DIRS.contains(&name)
}

fn glob_match(pattern: &str, full_path: &str, name: &str) -> bool {
    if pattern.contains('/') || pattern.contains('\\') {
        wildcard_match(pattern, full_path)
    } else {
        wildcard_match(pattern, name) || wildcard_match(pattern, full_path)
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut after_star_text) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
            continue;
        }
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            after_star_text = ti;
            continue;
        }
        if let Some(star_pos) = star {
            pi = star_pos + 1;
            after_star_text += 1;
            ti = after_star_text;
            continue;
        }
        return false;
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_tree_preserves_filters_pagination_and_rig_facts() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rig-list-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        for folder in ["src/deep", "target/build", ".hidden"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        for file in [
            "src/a.rs",
            "src/deep/b.rs",
            "target/build/c.rs",
            ".hidden/d.rs",
        ] {
            fs::write(dir.join(file), "").unwrap();
        }
        let tool = Search {
            root: Root {
                base: Some(dir.clone()),
                confine: true,
                ..Root::default()
            },
        };
        let mut context = ToolContext::default();
        let text = tool.call(&mut context, json!({"tree":true})).await.unwrap();
        assert_eq!(text, "src/\ntarget/\n");

        let mut context = ToolContext::default();
        let args = json!({"tree":true,"depth":5,"glob":"*.rs"});
        let text = tool.call(&mut context, args.clone()).await.unwrap();
        assert_eq!(text, "src/a.rs\nsrc/deep/b.rs\n");

        let mut context = ToolContext::default();
        let text = tool
            .call(
                &mut context,
                json!({"tree":true,"depth":5,"glob":"*.rs","limit":1}),
            )
            .await
            .unwrap();
        assert_eq!(text, "src/a.rs\n还有结果；续读 next_offset: 1\n");
        assert_eq!(
            context.result::<FilesListed>().unwrap().unwrap().entries,
            ["src/a.rs"]
        );
        let text = tool
            .call(
                &mut ToolContext::default(),
                json!({"tree":true,"depth":5,"glob":"*.rs","limit":1,"offset":1}),
            )
            .await
            .unwrap();
        assert_eq!(text, "src/deep/b.rs\n");
        fs::write(dir.join("src/a.rs"), "matching line\n").unwrap();
        let text = tool
            .call(&mut context, json!({"pattern":"matching","path":"src"}))
            .await
            .unwrap();
        assert!(text.contains("src/a.rs:1: matching line"), "{text}");
        assert!(tool
            .call(&mut context, json!({"tree":true,"pattern":"matching"}))
            .await
            .is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    /// 构建缓存（含自定义 CARGO_TARGET_DIR 名 `cargo-target`）不进正文查找。
    #[tokio::test]
    async fn pattern_search_skips_build_caches() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-search-cache-{}-{}",
            std::process::id(),
            rumi_core::protocol::now_ms()
        ));
        for folder in ["src", "cargo-target/debug", "node_modules/pkg"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
            fs::write(dir.join(folder).join("a.rs"), "needle here\n").unwrap();
        }
        let tool = Search {
            root: Root {
                base: Some(dir.clone()),
                confine: true,
                ..Root::default()
            },
        };
        let text = tool
            .call(&mut ToolContext::default(), json!({"pattern":"needle"}))
            .await
            .unwrap();
        assert_eq!(text, "src/a.rs:1: needle here", "{text}");
        let text = tool
            .call(&mut ToolContext::default(), json!({"tree":true,"depth":3}))
            .await
            .unwrap();
        assert_eq!(text, "cargo-target/\nnode_modules/\nsrc/\nsrc/a.rs\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
