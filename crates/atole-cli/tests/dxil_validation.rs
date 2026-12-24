use std::process::Command;

#[test]
fn validate_dxil_cli_runs_synthetic_profiles() {
    let bin = env!("CARGO_BIN_EXE_atole-cli");
    let output = Command::new(bin)
        .arg("--validate-dxil")
        .output()
        .expect("spawn atole-cli --validate-dxil");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "atole-cli --validate-dxil failed: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );

    if stdout.contains("validate_dxil: skipped=dxc_missing") {
        return;
    }

    assert!(
        stdout.contains("validate_dxil:"),
        "missing validate_dxil summary\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("dxc=ok"),
        "missing dxc=ok\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for profile in ["pso_no_dxr=ok", "pso_guarded=ok", "pso_miss=ok"] {
        assert!(
            stdout.contains(profile),
            "missing {profile}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
    if stdout.contains("debug_layer=on") {
        assert!(
            stdout.contains("info_queue_errors=0"),
            "debug layer reported errors\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}
