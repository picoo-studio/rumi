//! 把当前 git 短 sha 编进二进制：只给自更新比较（`update.rs` 判断主线有没有新提交），不外显（版本号只显示 semver）。
fn main() {
    let sha = std::process::Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string());
    println!("cargo:rustc-env=RUMI_GIT_SHA={sha}");
}
