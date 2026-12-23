use std::{
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    process::Command,
};

pub(crate) fn command(start: &str) -> io::Result<(File, Command)> {
    // xvfb-run finds a free display before Xvfb claims it. Keep the lock across
    // the child run and share it across test binaries, regardless of TMPDIR.
    let uid = fs::metadata("/proc/self")?.uid();
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(format!("/tmp/deskdive-xvfb-{uid}.lock"))?;
    lock.lock()?;

    // Arch searches immediately when parsing -a.
    let mut command = Command::new("xvfb-run");
    command.args(["-n", start, "-a"]);
    Ok((lock, command))
}
