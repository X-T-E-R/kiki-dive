//! Library-level CLI exit code, JSON output, and IPC error-mapping contracts
//! retained for the active `kiki_dive_runtime::cli` surface used by `apps/kiki-dive-cli`.

mod cli_shared_contracts {
    use kiki_dive_runtime::{
        cli::{ExitStatusCode, ipc_error_exit, ipc_output, machine_error, write_json},
        daemon::IpcResponse,
    };
    use std::io;

    #[test]
    fn exit_codes_machine_error_and_json_writer() {
        use ExitStatusCode::*;
        assert_eq!(
            [Ok, Runtime, Usage, Config, Unavailable, Blocked, SigInt, SigTerm].map(|c| c as u8),
            [0, 1, 2, 3, 4, 5, 130, 143]
        );
        assert_eq!(machine_error(Unavailable), "error: unavailable");
        let mut bytes = vec![];
        write_json(&mut bytes, &serde_json::json!({"state":"你好"})).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{\"state\":\"你好\"}\n");
    }

    #[test]
    fn ipc_output_maps_io_and_recording_errors_to_exit_codes() {
        use ExitStatusCode::{Blocked, Config, Runtime, Unavailable, Usage};
        use kiki_dive_runtime::recording::{RecordingError, RecordingErrorCode::*};

        assert_eq!(
            ipc_output(Err(io::Error::from(io::ErrorKind::TimedOut))),
            Err(Unavailable)
        );
        assert_eq!(
            ipc_output(Err(io::Error::from(io::ErrorKind::InvalidData))),
            Err(Config)
        );
        assert_eq!(
            ipc_output(Err(io::Error::from(io::ErrorKind::AlreadyExists))),
            Err(Blocked)
        );
        assert_eq!(ipc_error_exit("usage"), Usage);

        for (kind, code, exit) in [
            (NoFfmpeg, "no_ffmpeg", Unavailable),
            (CleanUnsupported, "clean_unsupported", Unavailable),
            (
                kiki_dive_runtime::recording::RecordingErrorCode::Unavailable,
                "unavailable",
                Unavailable,
            ),
            (DiskFull, "disk_full", Blocked),
            (AlreadyActive, "already_active", Blocked),
            (NotActive, "not_active", Blocked),
            (PermissionDenied, "permission_denied", Blocked),
            (EncoderFailed, "encoder_failed", Runtime),
            (IoError, "io_error", Runtime),
        ] {
            let response = IpcResponse::from(RecordingError::new(kind, "test"));
            assert_eq!(
                response,
                IpcResponse::Error {
                    code: code.into(),
                    message: "test".into()
                }
            );
            assert_eq!(ipc_output(Ok(response)), Err(exit));
        }
    }
}
