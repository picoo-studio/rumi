use std::fs;
use std::io;
use std::path::Path;

use rig_core::completion::ToolAnnotations;
use rig_core::tool::{
    ContextValue, OutputCut, Scope, Tool, ToolContext, ToolExecutionError, Touches,
};
use rig_tools::workspace::Root;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const NOISE_DIRS: [&str; 11] = [
    ".git",
    "target",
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

pub(crate) const DEFAULT_DEPTH: usize = 1;
pub(crate) const MAX_DEPTH: usize = 5;
pub(crate) const DEFAULT_LIMIT: usize = 200;
pub(crate) const MAX_LIMIT: usize = 500;
const TRUNCATED_HINT: &str = "已达上限被截断，请指定更具体的子目录或缩小范围";

#[derive(Clone, Debug, Default)]
pub(crate) struct BoundedList {
    pub(crate) root: Root,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct ListArgs {
    path: Option<String>,
    depth: Option<usize>,
    limit: Option<usize>,
    #[serde(default)]
    hidden: bool,
    glob: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FilesListed {
    root: String,
    entries: Vec<String>,
}

impl ContextValue for FilesListed {
    const KEY: &'static str = "files_listed";
}

#[derive(Clone, Debug)]
struct EffectiveArgs {
    path: String,
    depth: usize,
    limit: usize,
    hidden: bool,
    glob: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ListingOutcome {
    root: String,
    entries: Vec<String>,
    visited: usize,
    truncated: bool,
}

struct WalkState {
    entries: Vec<String>,
    visited: usize,
    truncated: bool,
}

impl Tool for BoundedList {
    const NAME: &'static str = "list";
    type Args = ListArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!("列出工作区文件和目录，目录以 `/` 结尾；默认深度 {DEFAULT_DEPTH}，最多 {MAX_DEPTH}；默认最多 {DEFAULT_LIMIT} 项，到上限即停，跳过 .git、target 等噪声目录。")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "目录；相对于工作区根目录"
                },
                "depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("递归深度，默认 {DEFAULT_DEPTH}")
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("返回数量上限，默认 {DEFAULT_LIMIT}")
                },
                "hidden": {
                    "type": "boolean",
                    "default": false,
                    "description": "包含隐藏文件"
                },
                "glob": {
                    "type": "string",
                    "description": "文件名通配符"
                }
            },
            "additionalProperties": false
        })
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
            .with_read_only(true)
            .with_open_world(false)
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        let path = args.path.as_deref().unwrap_or(".");
        Touches::Reads(Scope::Paths(vec![self.root.resolve(path)]))
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let args = normalize_args(args)?;
        let root = self.root.place(&args.path)?;
        let root_for_text = root.clone();
        let limit = args.limit;
        let outcome = tokio::task::spawn_blocking(move || collect_listing(&root, &args))
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))??;
        let text = render_output(&outcome.entries, limit, outcome.truncated);
        context.insert_result(FilesListed {
            root: root_for_text.to_string_lossy().into_owned(),
            entries: outcome.entries.clone(),
        })?;
        if outcome.truncated {
            context.insert_result(OutputCut {
                kept: rig_core::tool::KeptEnd::Start,
                kept_lines: outcome.entries.len(),
                total_lines: outcome.entries.len() + 1,
                spill: None,
            })?;
        }
        Ok(text)
    }
}

fn normalize_args(args: ListArgs) -> Result<EffectiveArgs, ToolExecutionError> {
    let depth = args.depth.unwrap_or(DEFAULT_DEPTH);
    if depth == 0 {
        return Err(ToolExecutionError::invalid_args("depth 必须至少为 1"));
    }
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
    if limit == 0 {
        return Err(ToolExecutionError::invalid_args("limit 必须至少为 1"));
    }
    Ok(EffectiveArgs {
        path: args.path.unwrap_or_else(|| ".".to_owned()),
        depth: depth.min(MAX_DEPTH),
        limit: limit.min(MAX_LIMIT),
        hidden: args.hidden,
        glob: args.glob.filter(|it| !it.is_empty()),
    })
}

fn collect_listing(
    root: &Path,
    args: &EffectiveArgs,
) -> Result<ListingOutcome, ToolExecutionError> {
    let root_kind = fs::symlink_metadata(root).map_err(|error| map_io(root, error))?;
    if !root_kind.is_dir() {
        return Err(ToolExecutionError::invalid_args(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let target_is_noise = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_noise_dir_name);
    let mut state = WalkState {
        entries: Vec::new(),
        visited: 0,
        truncated: false,
    };
    walk_dir(
        root,
        Path::new(""),
        args.depth,
        args.limit,
        args.hidden,
        args.glob.as_deref(),
        target_is_noise,
        &mut state,
    )?;
    Ok(ListingOutcome {
        root: root.to_string_lossy().into_owned(),
        entries: state.entries,
        visited: state.visited,
        truncated: state.truncated,
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    abs_dir: &Path,
    rel_dir: &Path,
    depth_left: usize,
    limit: usize,
    hidden: bool,
    glob: Option<&str>,
    target_is_noise: bool,
    state: &mut WalkState,
) -> Result<(), ToolExecutionError> {
    if depth_left == 0 || state.truncated {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(abs_dir).map_err(|error| map_io(abs_dir, error))? {
        let entry = entry.map_err(|error| map_io(abs_dir, error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        if !hidden && name.starts_with('.') {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| map_io(&entry.path(), error))?;
        entries.push((
            name,
            file_type.is_dir(),
            file_type.is_symlink(),
            entry.path(),
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, is_dir, is_symlink, path) in entries {
        if state.truncated {
            break;
        }
        state.visited += 1;
        let rel_path = rel_dir.join(&name);
        let rel_path_text = rel_path.to_string_lossy().replace('\\', "/");
        let matched = glob.is_none_or(|pattern| glob_match(pattern, &rel_path_text, &name));
        if matched {
            let shown = if is_dir {
                format!("{rel_path_text}/")
            } else {
                rel_path_text
            };
            state.entries.push(shown);
            if state.entries.len() >= limit {
                state.truncated = true;
                break;
            }
        }
        if !is_dir || is_symlink || depth_left <= 1 || target_is_noise {
            continue;
        }
        if is_noise_dir_name(&name) {
            continue;
        }
        walk_dir(
            &path,
            &rel_path,
            depth_left - 1,
            limit,
            hidden,
            glob,
            target_is_noise,
            state,
        )?;
    }
    Ok(())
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

fn render_output(entries: &[String], limit: usize, truncated: bool) -> String {
    let mut text = String::new();
    if entries.is_empty() {
        text.push_str("No files.\n");
    } else {
        for entry in entries {
            text.push_str(entry);
            text.push('\n');
        }
    }
    if truncated {
        text.push_str(&format!(
            "{TRUNCATED_HINT}（已返回 {} 条，上限 {} 条）\n",
            entries.len(),
            limit
        ));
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

