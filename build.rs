use std::{fs, path::Path, process::Command};

fn git(args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .output()
        .expect("Git is required to identify the Rumi build commit");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("Git output must be UTF-8")
        .trim()
        .to_string()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    embed_bot_duties();
    for path in ["HEAD", "packed-refs", "logs/HEAD"] {
        watch_git_path(path);
    }
    let head = git(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    if head != "HEAD" {
        watch_git_path(&head);
        watch_git_path(&format!("logs/{head}"));
    }
    let commit = git(&["rev-parse", "--verify", "HEAD"]);
    assert!(
        commit.len() >= 7 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Git HEAD must be a commit ID"
    );
    println!("cargo:rustc-env=RUMI_BUILD_COMMIT={}", &commit[..7]);
}

fn embed_bot_duties() {
    const DUTIES: &str = "src/prompts/duties";
    println!("cargo:rerun-if-changed={DUTIES}");
    let mut entries = Vec::new();
    for entry in fs::read_dir(DUTIES).expect("read repository bot definitions") {
        let entry = entry.expect("read bot directory entry");
        let duty = entry.path().join("duty.md");
        if !entry.file_type().expect("read bot entry type").is_dir() || !duty.is_file() {
            continue;
        }
        let name = entry.file_name().into_string().expect("UTF-8 bot name");
        let path = format!("/{DUTIES}/{name}/duty.md");
        entries.push(format!(
            "({name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), {path:?})))"
        ));
    }
    entries.sort_unstable();
    let out = Path::new(&std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR")).join("bot_duties.rs");
    fs::write(out, format!("&[{}]", entries.join(",\n"))).expect("write embedded bot definitions");
}

fn watch_git_path(name: &str) {
    let path = git_git_path(name);
    if Path::new(&path).exists() {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn git_git_path(name: &str) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-path", name])
        .output()
        .expect("Git is required to resolve watched paths");
    if output.status.success() {
        return String::from_utf8(output.stdout)
            .expect("Git output must be UTF-8")
            .trim()
            .to_string();
    }
    git(&["rev-parse", "--git-path", name])
}
