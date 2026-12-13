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
    let head = git(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    let branch_log = format!("logs/{head}");
    let mut args = vec![
        "rev-parse",
        "--git-path",
        "HEAD",
        "--git-path",
        "packed-refs",
        "--git-path",
        "logs/HEAD",
    ];
    if head != "HEAD" {
        args.extend(["--git-path", &head, "--git-path", &branch_log]);
    }
    args.extend(["--verify", "HEAD^{commit}"]);
    let metadata = git(&args);
    let mut lines = metadata.lines();
    let commit = lines.next_back().expect("Git HEAD must be a commit ID");
    assert_eq!(
        lines.clone().count(),
        if head == "HEAD" { 3 } else { 5 },
        "Git must return every watched path"
    );
    for path in lines {
        if Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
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
