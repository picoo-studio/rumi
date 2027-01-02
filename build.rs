//! 把当前 git 短 sha 编进二进制：只给自更新比较（`update.rs` 判断主线有没有新提交），不外显（版本号只显示 semver）。
//!
//! 必须显式声明 `rerun-if-changed` 指向 git 的 HEAD／index／远端 ref：否则「只提交、没改源码」的轮次
//! cargo 不会重跑 build.rs，编进去的还是上一次的 sha → 明明是最新构建，更新提示（↑）却永远亮着。
fn main() {
    for name in ["HEAD", "index", "refs/remotes/origin/main", "packed-refs"] {
        let path = std::process::Command::new("git")
            .args(["rev-parse", "--git-path", name])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(p) = path {
            println!("cargo:rerun-if-changed={p}");
        }
    }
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
