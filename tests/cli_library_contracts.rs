//! Pure library-level CLI grammar, dispatch, registration, and self-check probe
//! contracts retained after removing the legacy `deskdive` binary and TUI suite.

mod terminal_contracts {
    use clap::{CommandFactory, Parser};
    use deskdive::{
        cli::*,
        config::{AppConfig, MemoryStore},
        connect::{ConnectOutcome::*, HostKind},
        daemon::{DaemonIpc, IpcRequest, IpcResponse},
        i18n::Locale,
        telemetry::JsonlLedger,
    };
    use std::{fs, io, path::Path, sync::Mutex};

    #[test]
    fn grammar_and_machine_contracts() {
        Cli::command().debug_assert();
        for args in [
            "memory",
            "memory add example",
            "memory forget 0",
            "memory reload",
            "memory edit",
            "session reset",
            "session pause",
            "session resume",
            "session stop",
            "record start",
            "record stop",
            "record status",
            "uplink",
            "uplink prompt codex hello",
            "uplink cancel 00000000-0000-0000-0000-000000000000",
            "uplink steer 00000000-0000-0000-0000-000000000000 hello",
            "uplink progress 00000000-0000-0000-0000-000000000000 --after 3 --limit 10",
            "usage",
            "history",
            "self-check",
            "doctor --auth",
            "daemon run",
            "daemon start",
            "daemon stop",
            "daemon logs",
            "daemon status",
            "connect codex",
            "disconnect cursor",
            "bench --output local",
        ] {
            let cli = Cli::try_parse_from(
                ["deskdive"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .chain(["--json", "--locale", "ja"]),
            )
            .unwrap();
            assert!(cli.json && cli.command.is_some());
            assert_eq!(cli.locale, Some(Locale::Ja));
        }
        for args in [
            "ui",
            "run --headless --prompt hi --text-only",
            "mcp --print-config",
            "doctor --all-routes",
        ] {
            assert!(
                Cli::try_parse_from(["deskdive"].into_iter().chain(args.split_whitespace()))
                    .is_ok()
            );
        }
        let cli = Cli::try_parse_from([
            "deskdive",
            "--hud-anchor",
            "top-left",
            "--hud-style",
            "pill",
            "--skin",
            "diver",
            "--hud-scale",
            "1.5",
            "--hud-top-offset",
            "21",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        let hud = cli.hud_options(&AppConfig::default());
        assert_eq!(hud.scale, Some(1.5));
        assert_eq!(hud.top_offset, 21);
        assert!(Cli::try_parse_from(["deskdive", "--hud-scale", "NaN"]).is_err());
        for (i, o) in [(true, false), (false, true), (false, false)] {
            assert_eq!(decide_bare_launch(i, o), BareLaunchAction::Usage);
        }
        assert_eq!(decide_bare_launch(true, true), BareLaunchAction::Ui);
        use ExitStatusCode::*;
        assert_eq!(
            [
                Ok,
                Runtime,
                Usage,
                Config,
                Unavailable,
                Blocked,
                SigInt,
                SigTerm
            ]
            .map(|c| c as u8),
            [0, 1, 2, 3, 4, 5, 130, 143]
        );
        assert_eq!(machine_error(Unavailable), "error: unavailable");
        let mut bytes = vec![];
        write_json(&mut bytes, &serde_json::json!({"state":"你好"})).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{\"state\":\"你好\"}\n");
    }

    #[test]
    fn registration_round_trip() {
        for host in [
            HostKind::ClaudeCode,
            HostKind::Codex,
            HostKind::Cursor,
            HostKind::OpenCode,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("config");
            let section = if host == HostKind::OpenCode {
                "mcp"
            } else {
                "mcpServers"
            };
            let raw = if host == HostKind::Codex {
                "# keep\n[env]\nANTHROPIC_BASE_URL = 'private'\n[mcp_servers.other]\ncommand = 'keep'\n".to_owned()
            } else if host == HostKind::OpenCode {
                serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"private","OPENAI_BASE_URL":"user","GEMINI_API_KEY":"untouched"},"mcp":{"servers":{"other":{"type":"local","command":["keep"]}}}}).to_string()
            } else {
                serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"private","OPENAI_BASE_URL":"user","GEMINI_API_KEY":"untouched"},section:{"other":{"command":"keep"}}}).to_string()
            };
            let exe = std::env::current_exe().unwrap();
            let program = exe.to_str().unwrap();
            let change = |add: bool| {
                dispatch_connect(host, add.then_some(exe.as_path()), Some(&path)).unwrap()
            };
            assert_eq!(change(false), AlreadyDisconnected);
            assert!(!path.exists());
            fs::write(&path, &raw).unwrap();
            assert_eq!(change(true), Added);
            let registered = fs::read_to_string(&path).unwrap();
            if host == HostKind::Codex {
                let cfg = toml::from_str::<toml::Value>(&registered).unwrap();
                let d = &cfg["mcp_servers"]["deskdive"];
                assert_eq!(d["args"][0].as_str(), Some("mcp"));
                assert_eq!(d["command"].as_str(), Some(program));
            } else if host == HostKind::OpenCode {
                let cfg: serde_json::Value = serde_json::from_str(&registered).unwrap();
                assert_eq!(
                    cfg["mcp"]["servers"]["deskdive"],
                    serde_json::json!({"type":"local","command":[program,"mcp"]})
                );
                assert_eq!(cfg["env"]["ANTHROPIC_BASE_URL"], "private");
            } else {
                let cfg: serde_json::Value = serde_json::from_str(&registered).unwrap();
                assert_eq!(
                    cfg[section]["deskdive"],
                    serde_json::json!({"command":program,"args":["mcp"]})
                );
                assert_eq!(cfg["env"]["ANTHROPIC_BASE_URL"], "private");
            }
            assert_eq!(change(true), AlreadyConnected);
            assert_eq!(fs::read_to_string(&path).unwrap(), registered);
            assert_eq!(change(false), Removed);
            assert_eq!(change(false), AlreadyDisconnected);
            let restored = fs::read_to_string(&path).unwrap();
            if host == HostKind::Codex {
                assert_eq!(restored, raw);
            } else {
                let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
                assert_eq!(parse(&restored), parse(&raw));
            }
            fs::write(&path, "[").unwrap();
            assert!(dispatch_connect(host, Some(Path::new("bin")), Some(&path)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "[");

            let custom = if host == HostKind::Codex {
                "[mcp_servers.deskdive]\ncommand = \"custom\"\nargs = [\"mcp\"]\n".to_owned()
            } else if host == HostKind::OpenCode {
                serde_json::json!({"mcp":{"servers":{"deskdive":{"type":"local","command":["custom","mcp"]}}}}).to_string()
            } else {
                serde_json::json!({section:{"deskdive":{"command":"custom","args":["mcp"]}}})
                    .to_string()
            };
            fs::write(&path, &custom).unwrap();
            assert_eq!(
                dispatch_connect(host, Some(Path::new("Desk Dive")), Some(&path)).unwrap(),
                AlreadyConnected
            );
            assert_eq!(
                dispatch_connect(host, None, Some(&path)).unwrap(),
                AlreadyDisconnected
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), custom);
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<IpcRequest>>);
    impl DaemonIpc for Recorder {
        fn request(
            &self,
            r: IpcRequest,
        ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
            self.0.lock().unwrap().push(r);
            Box::pin(async { Ok(IpcResponse::Accepted) })
        }
    }

    #[tokio::test]
    async fn steer_never_replays_a_timed_out_mutation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Slow(AtomicUsize);
        impl DaemonIpc for Slow {
            fn request(
                &self,
                req: IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
                assert!(matches!(req, IpcRequest::UplinkSteer { .. }));
                self.0.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Err(io::ErrorKind::TimedOut.into()) })
            }
        }
        let ipc = Slow(AtomicUsize::new(0));
        let result = dispatch_uplink(
            &ipc,
            UplinkCommand::Steer {
                job_ref: uuid::Uuid::new_v4(),
                text: "one change".into(),
            },
        )
        .await;
        assert_eq!(ipc_output(result), Err(ExitStatusCode::Unavailable));
        assert_eq!(ipc.0.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn recording_dispatch_and_exit_codes() {
        use ExitStatusCode::{Blocked, Runtime, Unavailable};
        use deskdive::recording::{RecordingError, RecordingErrorCode::*};
        let ipc = Recorder::default();
        for action in [
            RecordCommand::Start,
            RecordCommand::Status,
            RecordCommand::Stop,
        ] {
            dispatch_record(&ipc, action).await.unwrap();
        }
        assert_eq!(
            *ipc.0.lock().unwrap(),
            [
                IpcRequest::RecordStart,
                IpcRequest::RecordStatus,
                IpcRequest::RecordStop
            ]
        );
        for (kind, code, exit) in [
            (NoFfmpeg, "no_ffmpeg", Unavailable),
            (CleanUnsupported, "clean_unsupported", Unavailable),
            (
                deskdive::recording::RecordingErrorCode::Unavailable,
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

    #[tokio::test]
    async fn injected_dispatch() {
        let ipc = Recorder::default();
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(temp.path(), &Default::default()).unwrap();
        let ledger = JsonlLedger::new(temp.path().to_owned()).unwrap();
        for action in [
            MemoryCommand::List,
            MemoryCommand::Add {
                entry: "readme".into(),
            },
            MemoryCommand::Forget { index: 0 },
            MemoryCommand::Reload,
        ] {
            dispatch_memory(&ipc, &store, action).await.unwrap();
        }
        dispatch_session(&ipc, SessionCommand::Reset).await.unwrap();
        dispatch_uplink(&ipc, UplinkCommand::List).await.unwrap();
        dispatch_uplink(
            &ipc,
            UplinkCommand::Prompt {
                name: "a".into(),
                text: "b".into(),
            },
        )
        .await
        .unwrap();
        dispatch_uplink(
            &ipc,
            UplinkCommand::Cancel {
                job_ref: uuid::Uuid::nil(),
            },
        )
        .await
        .unwrap();
        use IpcRequest::*;
        assert!(matches!(
            ipc.0.lock().unwrap().as_slice(),
            [
                MemoryRead { .. },
                MemoryAppend { .. },
                MemoryForget { .. },
                MemoryReload,
                ResetSession,
                UplinkList,
                UplinkPrompt { .. },
                UplinkCancel { .. }
            ]
        ));
        assert_eq!(dispatch_usage(&ledger, 1).unwrap().records, 0);
        assert!(dispatch_history(&ledger, 1).unwrap().is_empty());
    }

    impl DaemonProcess for Recorder {
        fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn start(&self) -> io::Result<u32> {
            Ok(42)
        }
        fn logs(&self) -> io::Result<Vec<String>> {
            Ok(vec!["ready".to_owned()])
        }
    }

    #[tokio::test]
    async fn management_json_end_to_end() {
        let ipc = Recorder::default();
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(temp.path(), &Default::default()).unwrap();
        let ledger = JsonlLedger::new(temp.path().to_owned()).unwrap();
        for args in [
            "memory",
            "session reset",
            "uplink list",
            "usage",
            "history",
            "daemon status",
            "daemon stop",
            "daemon run",
            "daemon start",
            "daemon logs",
        ] {
            let mut cli = Cli::try_parse_from(
                ["deskdive", "--locale", "zh-CN"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .chain(["--json"]),
            )
            .unwrap();
            let response =
                dispatch_management(&mut cli, &AppConfig::default(), &ipc, &ipc, &ledger, &store)
                    .await
                    .unwrap()
                    .unwrap();
            let mut out = Vec::new();
            write_json(&mut out, &response).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
                response
            );
            assert!(!out.contains(&27));
            assert_eq!(out.iter().filter(|v| **v == b'\n').count(), 1);
            match args {
                "usage" => assert_eq!(response["records"], 0),
                "history" => assert_eq!(response, serde_json::json!([])),
                "daemon start" => assert_eq!(response["pid"], 42),
                "daemon logs" => assert_eq!(response["logs"][0], "ready"),
                "daemon run" => assert_eq!(response["state"], "stopped"),
                _ => assert_eq!(response, "accepted"),
            }
        }
        assert!(
            ipc.0
                .lock()
                .unwrap()
                .ends_with(&[IpcRequest::StatusCurrent, IpcRequest::Shutdown])
        );
    }
}

mod self_check_probe_contracts {
    use deskdive::{
        desktop::FakeDesktop,
        overlay::{FakeOverlay, OverlayShape, PillState},
    };

    #[tokio::test(start_paused = true)]
    async fn probe_draws_then_clears() {
        let desktop = FakeDesktop::new();
        let overlay = FakeOverlay::new();
        let check = deskdive::cli::dispatch_self_check(&desktop, &overlay);
        let inspect = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let s = overlay.scene().unwrap();
            assert_eq!(s.pill, PillState::Ready);
            assert!(matches!(
                s.shapes.as_slice(),
                [OverlayShape::Arrow { .. }, OverlayShape::Label { .. }]
            ));
        };
        let (result, _) = tokio::join!(check, inspect);
        let report = result.unwrap();
        assert!(report.hud_visible && report.captured);
        assert_eq!(desktop.observations().len(), 1);
        assert!(overlay.scene().unwrap().shapes.is_empty());
        assert!(desktop.recorded().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[ignore = "live desktop gui e2e"]
    #[tokio::test]
    async fn native_display_check() {
        if std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none()
        {
            let result = deskdive::diagnostics::run_local_self_check(
                &deskdive::config::AppConfig::default(),
                Default::default(),
            )
            .await
            .unwrap();
            assert!(result.captured && result.hud_visible);
        }
    }
}
