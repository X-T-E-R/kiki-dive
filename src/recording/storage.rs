//! Keep the in-progress movie and its final name on the same filesystem.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{RecordingError, RecordingErrorCode};
use crate::config::RecordingSettings;

pub struct RecordingFile {
    dir: PathBuf,
    stem: String,
    temp: PathBuf,
}

fn io_error(error: io::Error) -> RecordingError {
    let code = match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => RecordingErrorCode::DiskFull,
        io::ErrorKind::PermissionDenied => RecordingErrorCode::PermissionDenied,
        _ => RecordingErrorCode::IoError,
    };
    RecordingError::new(code, error.to_string())
}

fn timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut days = secs / 86_400;
    let mut year = 1970;
    let february = loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let length = if leap { 366 } else { 365 };
        if days < length {
            break if leap { 29 } else { 28 };
        }
        days -= length;
        year += 1;
    };
    let mut month = 1;
    for length in [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    format!(
        "{year:04}{month:02}{:02}-{:02}{:02}{:02}",
        days + 1,
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60
    )
}

impl RecordingFile {
    pub fn prepare(settings: &RecordingSettings, time: SystemTime) -> Result<Self, RecordingError> {
        let dir = settings.resolved_dir().ok_or_else(|| {
            RecordingError::new(
                RecordingErrorCode::IoError,
                "No recording directory configured",
            )
        })?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir).map_err(io_error)?;
        let stem = format!("deskdive-{}", timestamp(time));
        let temp = dir.join(format!(".{stem}-{}.part.mp4", std::process::id()));
        let file = Self { dir, stem, temp };
        file.check_limit(settings.max_disk_mb)?;
        // Probe write access without leaving an existing destination for native writers.
        File::create_new(&file.temp).map_err(io_error)?;
        fs::remove_file(&file.temp).map_err(io_error)?;
        Ok(file)
    }

    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// The part file and native sidecars are regular files in this same directory.
    pub fn check_limit(&self, max_disk_mb: Option<u64>) -> Result<(), RecordingError> {
        let Some(mb) = max_disk_mb.filter(|&mb| mb > 0) else {
            return Ok(());
        };
        let mut total = 0u64;
        for entry in fs::read_dir(&self.dir).map_err(io_error)? {
            let metadata = entry.and_then(|e| e.metadata()).map_err(io_error)?;
            if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
        if total >= mb.saturating_mul(1024 * 1024) {
            return Err(RecordingError::new(
                RecordingErrorCode::DiskFull,
                "Recording directory has reached its disk limit",
            ));
        }
        Ok(())
    }

    pub fn finalize(self) -> Result<PathBuf, RecordingError> {
        File::options()
            .write(true)
            .open(&self.temp)
            .and_then(|file| file.sync_all())
            .map_err(io_error)?;
        let mut path = self.dir.join(format!("{}.mp4", self.stem));
        let mut suffix = 2;
        while path.try_exists().map_err(io_error)? {
            path = self.dir.join(format!("{}-{suffix}.mp4", self.stem));
            suffix += 1;
        }
        fs::rename(&self.temp, &path).map_err(io_error)?;
        #[cfg(unix)]
        let _ = File::open(&self.dir).and_then(|dir| dir.sync_all());
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_disk_mb_zero_disables_disk_limit_instead_of_failing_disk_full() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("existing.mp4"), vec![0u8; 4096]).expect("seed file");
        let file = RecordingFile {
            dir: tmp.path().to_path_buf(),
            stem: "test".to_owned(),
            temp: tmp.path().join(".test.part.mp4"),
        };
        assert!(
            file.check_limit(Some(0)).is_ok(),
            "max_disk_mb = Some(0) must disable disk cap rather than returning DiskFull"
        );
        assert!(file.check_limit(None).is_ok());
    }
}
