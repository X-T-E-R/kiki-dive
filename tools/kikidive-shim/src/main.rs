use std::{env, io, process::Command};

fn main() -> io::Result<()> {
    let shim = env::current_exe()?;
    let core = shim.with_file_name(format!("kiki-dive{}", env::consts::EXE_SUFFIX));
    let mut command = Command::new(&core);
    command
        .arg("--cli")
        .args(env::args_os().skip(1))
        .env("KIKIDIVE_SHIM_EXE", shim);

    #[cfg(unix)]
    let error = std::os::unix::process::CommandExt::exec(&mut command);
    #[cfg(windows)]
    let error = {
        kikidive_shim::prevent_extra_stdio_inheritance()?;
        run_windows(&mut command)
    };
    Err(io::Error::new(
        error.kind(),
        format!("could not launch {}: {error}", core.display()),
    ))
}

#[cfg(windows)]
fn run_windows(command: &mut Command) -> io::Error {
    use std::os::windows::process::CommandExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }
    // Console broadcasts Ctrl+C and Ctrl+Break to the attached core as well.
    // Keep waiting for its exit rather than inheriting an ignore flag into it.
    extern "system" fn wait_for_core(event: u32) -> i32 {
        i32::from(matches!(event, 0 | 1))
    }
    // SAFETY: The handler has static lifetime, the console callback ABI and no state.
    if unsafe { SetConsoleCtrlHandler(wait_for_core, 1) } == 0 {
        return io::Error::last_os_error();
    }
    match command.creation_flags(0x0800_0000).status() {
        Ok(status) => std::process::exit(status.code().expect("Windows process exit code")),
        Err(error) => error,
    }
}
