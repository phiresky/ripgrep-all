use std::process::Command;

#[test]
fn fzf_helpers_show_usage_without_launching_an_external_program() {
    for (binary, usage) in [
        (env!("CARGO_BIN_EXE_rga-fzf"), "rga-fzf [QUERY]"),
        (
            env!("CARGO_BIN_EXE_rga-fzf-open"),
            "rga-fzf-open <QUERY> <FILE>",
        ),
    ] {
        for option in ["-h", "--help"] {
            let output = Command::new(binary)
                .arg(option)
                .env("PATH", "")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{binary} {option}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains(usage));
        }
    }
}
