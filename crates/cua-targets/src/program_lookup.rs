//! Windows program lookup for configured command names.
//!
//! `CreateProcessW` only tries `.exe` for a bare name, so script launchers such as
//! `npx` (`npx.cmd`) are never found. Resolving the full path first is enough: given a
//! `.cmd`/`.bat` path, `std::process::Command` starts `cmd.exe` itself and escapes the
//! arguments, or refuses the ones it cannot escape safely.

use std::path::{Path, PathBuf};

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Find the file that `command` means, searching `dirs` the way a Windows shell does.
///
/// Extensionless matches are skipped: npm installs a POSIX shell script right next to
/// every `.cmd` shim, and Windows cannot run it.
pub(crate) fn find_windows_program(
    command: &str,
    dirs: &[PathBuf],
    pathext: &str,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let extensions: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|ext| ext.len() > 1 && ext.starts_with('.'))
        .collect();
    let file_name = command.rsplit(['\\', '/']).next().unwrap_or(command);
    let has_known_extension = file_name.rfind('.').is_some_and(|dot| {
        extensions
            .iter()
            .any(|ext| ext.eq_ignore_ascii_case(&file_name[dot..]))
    });
    let candidates = |base: &Path| -> Vec<PathBuf> {
        if has_known_extension {
            return vec![base.to_path_buf()];
        }
        extensions
            .iter()
            .map(|ext| {
                let mut name = base.as_os_str().to_owned();
                name.push(ext.to_ascii_lowercase());
                PathBuf::from(name)
            })
            .collect()
    };
    let is_path = file_name.len() != command.len() || command.contains(':');
    if is_path {
        return candidates(Path::new(command))
            .into_iter()
            .find(|path| is_file(path));
    }
    dirs.iter()
        .flat_map(|dir| candidates(&dir.join(command)))
        .find(|path| is_file(path))
}

/// Resolve `command` against the environment the child will get: `path_override` wins
/// over this process's `PATH`. Falls back to the original text so the spawn error still
/// names what the user configured.
#[cfg(windows)]
pub(crate) fn resolve_program(command: &str, path_override: Option<&str>) -> PathBuf {
    let path = path_override
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_owned());
    find_windows_program(command, &dirs, &pathext, &|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(command))
}

#[cfg(not(windows))]
pub(crate) fn resolve_program(command: &str, _path_override: Option<&str>) -> PathBuf {
    let _ = (find_windows_program, DEFAULT_PATHEXT);
    PathBuf::from(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(command: &str, dirs: &[&str], files: &[&str]) -> Option<PathBuf> {
        let dirs: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        find_windows_program(command, &dirs, DEFAULT_PATHEXT, &|path| {
            files.iter().any(|file| file == path)
        })
    }

    #[test]
    fn bare_name_finds_the_cmd_shim_and_skips_the_posix_script_beside_it() {
        assert_eq!(
            find("npx", &["/sys", "/node"], &["/node/npx", "/node/npx.cmd"]),
            Some(PathBuf::from("/node/npx.cmd"))
        );
    }

    #[test]
    fn earlier_directory_wins_and_exe_precedes_cmd_inside_one_directory() {
        assert_eq!(
            find("tool", &["/a", "/b"], &["/a/tool.cmd", "/b/tool.exe"]),
            Some(PathBuf::from("/a/tool.cmd"))
        );
        assert_eq!(
            find("tool", &["/a"], &["/a/tool.cmd", "/a/tool.exe"]),
            Some(PathBuf::from("/a/tool.exe"))
        );
    }

    #[test]
    fn explicit_paths_and_extensions_are_respected() {
        assert_eq!(
            find("/node/npx", &[], &["/node/npx.cmd"]),
            Some(PathBuf::from("/node/npx.cmd"))
        );
        assert_eq!(
            find("npx.CMD", &["/node"], &["/node/npx.CMD"]),
            Some(PathBuf::from("/node/npx.CMD"))
        );
        // A dot that is not an executable extension is part of the name.
        assert_eq!(
            find("python3.11", &["/py"], &["/py/python3.11.exe"]),
            Some(PathBuf::from("/py/python3.11.exe"))
        );
        assert_eq!(find("missing", &["/node"], &["/node/npx.cmd"]), None);
    }
}
