use std::{path::Path, process::Command};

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
    for path in ["HEAD", "packed-refs"] {
        watch_git_path(path);
    }
    let head = git(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    if head != "HEAD" {
        watch_git_path(&head);
    }
    let commit = git(&["rev-parse", "--verify", "HEAD"]);
    assert!(
        commit.len() >= 7 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Git HEAD must be a commit ID"
    );
    println!("cargo:rustc-env=RUMI_BUILD_COMMIT={}", &commit[..7]);
}

fn watch_git_path(name: &str) {
    let path = git(&["rev-parse", "--git-path", name]);
    if Path::new(&path).exists() {
        println!("cargo:rerun-if-changed={path}");
    }
}
