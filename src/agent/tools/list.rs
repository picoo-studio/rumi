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
        format!(
            "List files/directories under a target path. Defaults to depth {DEFAULT_DEPTH}, never deeper than {MAX_DEPTH}, and keeps at most {DEFAULT_LIMIT} entries (hard max {MAX_LIMIT}); traversal stops as soon as the limit is reached. Entries are relative to the listed directory, one per line, directories end with `/`. Recursion skips noisy descendants (.git, target, node_modules, etc.); narrow with path/depth/limit/glob."
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory to list, relative to workspace root. Defaults to current directory."
                },
                "depth": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("How many levels to recurse. Defaults to {DEFAULT_DEPTH}; values above {MAX_DEPTH} are clamped.")
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": format!("Maximum entries to return. Defaults to {DEFAULT_LIMIT}; values above {MAX_LIMIT} are clamped.")
                },
                "hidden": {
                    "type": "boolean",
                    "default": false,
                    "description": "Include dot-prefixed entries."
                },
                "glob": {
                    "type": "string",
                    "description": "Simple wildcard filter supporting `*` and `?`."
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("acme-demo-{tag}-{stamp}-{id}"));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn root(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn mkdir(path: &Path) {
        fs::create_dir_all(path).unwrap();
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            mkdir(parent);
        }
        fs::write(path, b"sample").unwrap();
    }

    fn default_args() -> EffectiveArgs {
        normalize_args(ListArgs::default()).unwrap()
    }

    fn count_tree_entries(root: &Path) -> usize {
        fn walk(path: &Path) -> usize {
            let mut total = 0usize;
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                total += 1;
                if entry.file_type().unwrap().is_dir() {
                    total += walk(&entry.path());
                }
            }
            total
        }
        walk(root)
    }

    #[test]
    fn default_depth_lists_single_level_only() {
        let temp = TempDir::new("depth-default");
        touch(&temp.root().join("sample-lib.rs"));
        touch(&temp.root().join("widget-src/deep.rs"));
        touch(&temp.root().join("widget-src/nested/more.rs"));

        let args = default_args();
        let out = collect_listing(temp.root(), &args).unwrap();

        assert!(out.entries.contains(&"sample-lib.rs".to_string()));
        assert!(out.entries.contains(&"widget-src/".to_string()));
        assert!(!out
            .entries
            .iter()
            .any(|it| it.contains("widget-src/deep.rs")));
    }

    #[test]
    fn limit_stops_early_and_reports_truncation() {
        let temp = TempDir::new("limit-stop");
        for index in 0..35 {
            touch(&temp.root().join(format!("sample-lib-{index:02}.rs")));
        }
        touch(&temp.root().join("zzz-late/marker.txt"));
        for index in 0..200 {
            touch(&temp.root().join(format!("zzz-late/deep-{index:03}.txt")));
        }
        let args = normalize_args(ListArgs {
            depth: Some(3),
            limit: Some(5),
            ..ListArgs::default()
        })
        .unwrap();

        let out = collect_listing(temp.root(), &args).unwrap();
        let text = render_output(&out.entries, args.limit, out.truncated);
        let total_entries = count_tree_entries(temp.root());

        assert!(out.entries.len() <= 5);
        assert!(text.contains(TRUNCATED_HINT));
        assert!(!out
            .entries
            .iter()
            .any(|it| it.contains("zzz-late/marker.txt")));
        assert!(out.visited < total_entries);
    }

    #[test]
    fn depth_rules_validate_and_clamp() {
        let temp = TempDir::new("depth-limit");
        touch(&temp.root().join("a/b/c/d/visible-at-depth-5.rs"));
        touch(&temp.root().join("a/b/c/d/e/not-visible-when-depth-5.rs"));

        let depth_2 = normalize_args(ListArgs {
            depth: Some(2),
            ..ListArgs::default()
        })
        .unwrap();
        let out_depth_2 = collect_listing(temp.root(), &depth_2).unwrap();
        assert!(out_depth_2.entries.contains(&"a/".to_string()));
        assert!(out_depth_2.entries.contains(&"a/b/".to_string()));
        assert!(!out_depth_2.entries.iter().any(|it| it.contains("a/b/c/")));

        let depth_0 = normalize_args(ListArgs {
            depth: Some(0),
            ..ListArgs::default()
        });
        assert!(depth_0.is_err());

        let depth_6 = normalize_args(ListArgs {
            depth: Some(6),
            ..ListArgs::default()
        })
        .unwrap();
        assert_eq!(depth_6.depth, MAX_DEPTH);
        let out_depth_6 = collect_listing(temp.root(), &depth_6).unwrap();
        assert!(out_depth_6
            .entries
            .contains(&"a/b/c/d/visible-at-depth-5.rs".to_string()));
        assert!(!out_depth_6
            .entries
            .iter()
            .any(|it| it.contains("not-visible-when-depth-5.rs")));
    }

    #[test]
    fn skips_noise_directories_but_allows_direct_target_listing() {
        let temp = TempDir::new("noise");
        touch(&temp.root().join("widget-src/deep.rs"));
        touch(&temp.root().join("node_modules/pkg/index.js"));
        touch(&temp.root().join("target/debug/app"));
        touch(&temp.root().join(".git/HEAD"));

        let root_args = normalize_args(ListArgs {
            depth: Some(3),
            ..ListArgs::default()
        })
        .unwrap();
        let root_out = collect_listing(temp.root(), &root_args).unwrap();
        assert!(root_out.entries.contains(&"node_modules/".to_string()));
        assert!(root_out.entries.contains(&"target/".to_string()));
        assert!(!root_out
            .entries
            .iter()
            .any(|it| it.contains("node_modules/pkg/index.js")));
        assert!(!root_out
            .entries
            .iter()
            .any(|it| it.contains("target/debug/app")));
        assert!(!root_out.entries.iter().any(|it| it.contains(".git/HEAD")));

        let node_modules_args = normalize_args(ListArgs {
            path: Some("node_modules".to_string()),
            depth: Some(5),
            ..ListArgs::default()
        })
        .unwrap();
        let node_modules_out =
            collect_listing(&temp.root().join("node_modules"), &node_modules_args).unwrap();
        assert!(node_modules_out.entries.contains(&"pkg/".to_string()));
        assert!(!node_modules_out
            .entries
            .iter()
            .any(|it| it.contains("pkg/index.js")));
    }
}
