#[test]
fn reports_compiled_backends_without_opening_a_terminal() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_systemscape"))
        .arg("--renderers")
        .output()
        .unwrap();
    assert!(output.status.success());
    let expected = if cfg!(feature = "tgk") {
        "ansi tgk"
    } else {
        "ansi"
    };
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
}
