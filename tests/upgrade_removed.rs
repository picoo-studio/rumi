use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rumi"))
        .args(args)
        .output()
        .expect("run rumi")
}

#[test]
fn upgrade_commands_fail_with_single_guidance() {
    let cases = [
        vec!["upgrade"],
        vec!["upgrade", "check"],
        vec!["upgrade", "install"],
        vec!["upgrade", "install", "--target", "/tmp/fake"],
        vec!["upgrade", "--help"],
        vec!["upgrade", "anything", "else"],
    ];
    for args in cases {
        let output = run(&args);
        assert!(!output.status.success(), "args={args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.trim().is_empty(), "args={args:?}, stdout={stdout}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.trim(), "rumi: 已移除，请用 rumi update", "args={args:?}");
    }
}

#[test]
fn help_no_longer_advertises_upgrade_subcommands() {
    let output = run(&["--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("upgrade check"));
    assert!(!stdout.contains("upgrade install"));
    assert!(stdout.contains("rumi update"));
}
