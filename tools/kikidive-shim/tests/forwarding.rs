use std::{
    env, fs,
    io::{Read, Write},
    process::{Command, Stdio},
};

fn main() {
    let suffix = env::consts::EXE_SUFFIX;
    let shim_name = format!("kikidive{suffix}");
    if env::args().nth(1).as_deref() == Some("--cli") {
        assert!(
            env::args()
                .skip(2)
                .eq(["参数 with spaces", "", "--json"].map(String::from))
        );
        assert_eq!(
            fs::canonicalize(env::var_os("KIKIDIVE_SHIM_EXE").unwrap()).unwrap(),
            env::current_exe()
                .unwrap()
                .with_file_name(shim_name)
                .canonicalize()
                .unwrap()
        );
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        std::io::stdout().write_all(&input).unwrap();
        eprint!("child stderr");
        std::process::exit(37);
    }

    let dir = env::temp_dir().join(format!("kikidive shim {}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let shim = dir.join(shim_name);
    let core = dir.join(format!("kiki-dive{suffix}"));
    fs::copy(env!("CARGO_BIN_EXE_kikidive-shim"), &shim).unwrap();
    let mut command = Command::new(&shim);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    let missing = command.output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("kiki-dive"));
    fs::copy(env::current_exe().unwrap(), core).unwrap();
    let mut child = command
        .args(["参数 with spaces", "", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = b"\x00hello\n\xff";
    child.stdin.take().unwrap().write_all(payload).unwrap();
    let output = child.wait_with_output().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(output.status.code(), Some(37), "{output:?}");
    assert_eq!(output.stdout, payload);
    assert_eq!(output.stderr, b"child stderr");
    println!("forwarding: missing target and three-stream round trip passed");
}
