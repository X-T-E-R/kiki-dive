use std::{
    io::Write,
    process::{Command, Stdio},
};

use serde_json::{Value, json};

#[test]
fn desktop_cli_version_and_piped_json_use_the_cli_not_the_gui() {
    let home = tempfile::tempdir().unwrap();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kiki-dive"));
        command
            .env("KIKIDIVE_HOME", home.path())
            .env_remove("KIKIDIVE_SHIM_EXE")
            .arg("--cli");
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        command
    };
    let version = cli().arg("--version").output().unwrap();
    assert!(version.status.success(), "{version:?}");
    assert_eq!(String::from_utf8(version.stdout).unwrap().trim(), "kikidive 0.6.0");

    let mut child = cli()
        .args(["operator", "run", "--stdin", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(error["error"], "invalid_contract", "{error}");
}

#[test]
fn mcp_config_uses_only_a_sibling_shim() {
    use std::{env, fs, path::Path};
    let original = Path::new(env!("CARGO_BIN_EXE_kiki-dive"));
    let bundle = tempfile::tempdir_in(original.parent().unwrap()).unwrap();
    let core = bundle.path().join(original.file_name().unwrap());
    fs::hard_link(original, &core).unwrap();
    let shim = bundle.path().join(format!("kikidive{}", env::consts::EXE_SUFFIX));
    fs::copy(env::current_exe().unwrap(), &shim).unwrap();
    for (candidate, expected, args) in [
        (shim.clone(), &shim, json!(["mcp"])),
        (env::current_exe().unwrap(), &core, json!(["--cli", "mcp"])),
    ] {
        let mut command = Command::new(&core);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        let output = command
            .env("KIKIDIVE_HOME", bundle.path())
            .env("KIKIDIVE_SHIM_EXE", candidate)
            .args(["--cli", "mcp", "--print-config"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
        let server = &parsed["mcpServers"]["kiki-dive"];
        assert_eq!(server["args"], args);
        assert_eq!(Path::new(server["command"].as_str().unwrap()), expected);
    }
}

#[cfg(windows)]
fn hidden_shell(home: &std::path::Path) -> Command {
    use std::os::windows::process::CommandExt;
    // Let cmd perform the redirection: Stdio::null() directly on the GUI binary sets
    // STARTF_USESTDHANDLES, preventing AttachConsole from replacing its handles.
    let mut shell = Command::new("cmd.exe");
    shell
        .creation_flags(0x0800_0000)
        .env("KIKIDIVE_HOME", home)
        .env("CORE", env!("CARGO_BIN_EXE_kiki-dive"))
        .args(["/d", "/s", "/c"]);
    shell
}

#[cfg(windows)]
#[test]
fn desktop_cli_nul_output_does_not_leak_to_console() {
    use std::{
        fs::File,
        os::windows::{io::AsRawHandle, process::CommandExt},
    };
    use windows_sys::Win32::System::Console::{COORD, ReadConsoleOutputCharacterW};

    if std::env::var_os("KIKIDIVE_CONSOLE_READER").is_some() {
        let console = File::open("CONOUT$").unwrap();
        let mut text = [0u16; 512];
        let mut read = 0;
        // SAFETY: The console stays open and the character count fits the output buffer.
        let ok = unsafe {
            ReadConsoleOutputCharacterW(
                console.as_raw_handle(),
                text.as_mut_ptr(),
                text.len() as u32,
                COORD { X: 0, Y: 0 },
                &mut read,
            )
        };
        assert_ne!(ok, 0);
        let screen = String::from_utf16_lossy(&text[..read as usize]);
        assert_eq!(screen.trim(), "kikidive 0.6.0", "expected only the CONOUT$ write");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let result = hidden_shell(home.path())
        .env("KIKIDIVE_CONSOLE_READER", std::env::current_exe().unwrap())
        .raw_arg(concat!(
            r#"""%CORE%" --cli --version > NUL && "%CORE%" --cli --version > CONOUT$ && "#,
            r#""%KIKIDIVE_CONSOLE_READER%" --exact desktop_cli_nul_output_does_not_leak_to_console""#,
        ))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{stdout} {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(windows)]
#[test]
fn desktop_cli_nul_input_returns_eof() {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject};

    let home = tempfile::tempdir().unwrap();
    let mut shell = hidden_shell(home.path())
        .raw_arg(r#"""%CORE%" --cli operator run --stdin --json < NUL""#)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // SAFETY: The shell owns its process handle until wait_with_output consumes it.
    if unsafe { WaitForSingleObject(shell.as_raw_handle(), 5_000) } == WAIT_TIMEOUT {
        Command::new("taskkill")
            .creation_flags(0x0800_0000)
            .args(["/PID", &shell.id().to_string(), "/T", "/F"])
            .output()
            .unwrap();
        shell.wait().unwrap();
        panic!("operator run blocked on console input instead of reading NUL EOF");
    }
    let output = shell.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(error["error"], "invalid_contract");
    assert!(error["detail"].as_str().unwrap().contains("EOF"), "{error}");
}
