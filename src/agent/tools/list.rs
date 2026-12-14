use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rig_core::completion::ToolAnnotations;
use rig_core::tool::{Scope, Tool, ToolContext, ToolExecutionError, Touches};
use rig_tools::workspace::Root;
use rig_tools::FilesListed;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::prompts::tools::workspace as prompt;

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

const DEFAULT_DEPTH: usize = 1;
const MAX_DEPTH: usize = 5;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 500;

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
    offset: usize,
    #[serde(default)]
    hidden: bool,
    glob: Option<String>,
}

struct Listing {
    args: ListArgs,
    root: PathBuf,
    limit: usize,
    skip: usize,
    entries: Vec<String>,
}

impl Tool for BoundedList {
    const NAME: &'static str = "list";
    type Args = ListArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        prompt::list(DEFAULT_DEPTH, MAX_DEPTH, DEFAULT_LIMIT)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": prompt::LIST_PATH
                },
                "depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": prompt::list_depth(DEFAULT_DEPTH)
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": prompt::list_limit(DEFAULT_LIMIT)
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "续读使用上次的 next_offset，其余过滤条件保持不变"
                },
                "hidden": {
                    "type": "boolean",
                    "default": false,
                    "description": prompt::LIST_HIDDEN
                },
                "glob": {
                    "type": "string",
                    "description": prompt::LIST_GLOB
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
        let depth = args.depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH);
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        if depth == 0 {
            return Err(ToolExecutionError::invalid_args("depth 必须至少为 1"));
        }
        if limit == 0 {
            return Err(ToolExecutionError::invalid_args("limit 必须至少为 1"));
        }
        let root = self.root.place(args.path.as_deref().unwrap_or("."))?;
        let offset = args.offset;
        let mut listing = Listing {
            args,
            root: root.clone(),
            limit: limit + 1,
            skip: offset,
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
    async fn bounded_list_preserves_filters_and_publishes_rig_facts() {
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
        let tool = BoundedList {
            root: Root {
                base: Some(dir.clone()),
                confine: true,
                ..Root::default()
            },
        };
        let mut context = ToolContext::default();
        let text = tool.call(&mut context, ListArgs::default()).await.unwrap();
        assert_eq!(text, "src/\ntarget/\n");

        let mut context = ToolContext::default();
        let args = ListArgs {
            depth: Some(5),
            glob: Some("*.rs".into()),
            ..ListArgs::default()
        };
        let text = tool.call(&mut context, args.clone()).await.unwrap();
        assert_eq!(text, "src/a.rs\nsrc/deep/b.rs\n");

        let mut context = ToolContext::default();
        let text = tool
            .call(
                &mut context,
                ListArgs {
                    limit: Some(1),
                    ..args.clone()
                },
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
                ListArgs {
                    limit: Some(1),
                    offset: 1,
                    ..args
                },
            )
            .await
            .unwrap();
        assert_eq!(text, "src/deep/b.rs\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
