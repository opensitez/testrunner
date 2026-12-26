use std::{fs, process::Command};

#[test]
fn profile_selects_test_directory_from_nested_working_directory() {
    let dir = std::env::temp_dir().join(format!("runner-profile-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::create_dir(dir.join("spec")).unwrap();
    fs::write(dir.join("spec/case.js"), "").unwrap();
    fs::write(
        dir.join("testrunner.json"),
        r#"{
        "protocol":"command","command":["unused"],"tests":"missing",
        "profiles":{"js":{"tests":"spec","suites":{"all":"spec"}}}
    }"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_testrunner"))
        .current_dir(dir.join("spec"))
        .args(["run", "--profile", "js", "all", "--list"])
        .output()
        .unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .replace('\\', "/"),
        "spec/case.js"
    );
}
