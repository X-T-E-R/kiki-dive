use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use zenpi::ssh::recovery::SceneRestorer;
use zenpi::ssh::transport::{SshInvocationOptions, build_remote_resume_request, build_ssh_argv};
use zenpi::ssh::{ResolvedHost, SshConfig, load_ssh_config};
use zenpi::synergy::agent_graph::{
    PartitionOptions, discover_project_agent_graph, partition_agent_graph_with_options,
    to_json_bytes,
};
use zenpi::synergy::bento::{
    BentoLayoutSpec, FreeformLayoutSpec, FreeformNode, LayoutPreset, LivePaneFilter,
    MAX_BENTO_SPEC_BYTES, PageViewMode, PresetKind,
};
use zenpi::synergy::durable::{is_retired_goal_cursor_key, load_checkpoint};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(handled) = try_synergy_subcommand(&args) {
        return match handled {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("zenpi: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match zenpi::core::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zenpi: {error}");
            ExitCode::FAILURE
        }
    }
}

fn try_synergy_subcommand(args: &[String]) -> Option<Result<(), String>> {
    match args.first().map(String::as_str) {
        Some("layout") => Some(cmd_layout(&args[1..])),
        Some("dag") => Some(cmd_dag(&args[1..])),
        Some("ssh") => Some(cmd_ssh(&args[1..])),
        _ => None,
    }
}

fn cmd_layout(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("export") => {
            let spec = match args.get(1).map(|s| s.to_ascii_lowercase()).as_deref() {
                None | Some("project") => BentoLayoutSpec::preset_default(PresetKind::Project),
                Some("goal") => BentoLayoutSpec::preset_default(PresetKind::Goal),
                Some("learn") => BentoLayoutSpec::preset_default(PresetKind::Learn),
                Some("review") => BentoLayoutSpec::preset_default(PresetKind::Review),
                Some("session") => BentoLayoutSpec::preset_default(PresetKind::Session),
                Some("freeform") => BentoLayoutSpec::freeform_default(FreeformLayoutSpec {
                    root: Some(FreeformNode::leaf("chat")),
                    magnified: None,
                }),
                Some("dashboard") => BentoLayoutSpec::dashboard_default(),
                Some(other) => return Err(format!("unknown layout preset `{other}`")),
            };
            let bytes = spec.to_json_bytes().map_err(|e| e.to_string())?;
            print!("{}", String::from_utf8_lossy(&bytes));
            Ok(())
        }
        Some("import") => {
            let path = args
                .get(1)
                .ok_or_else(|| "usage: zenpi layout import <path> [--out <dest>]".to_owned())?;
            let mut out_path: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--out" => {
                        i += 1;
                        let dest = args
                            .get(i)
                            .ok_or_else(|| "--out requires a destination path".to_owned())?;
                        out_path = Some(PathBuf::from(dest));
                    }
                    other => return Err(format!("unknown flag `{other}`")),
                }
                i += 1;
            }
            let file = std::fs::File::open(path).map_err(|e| format!("open `{path}`: {e}"))?;
            let mut bytes = Vec::new();
            file.take((MAX_BENTO_SPEC_BYTES as u64).saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|e| format!("read `{path}`: {e}"))?;
            let spec = BentoLayoutSpec::from_json_bytes(&bytes).map_err(|e| e.to_string())?;
            if let Some(dest) = &out_path {
                let normalized = spec.to_json_bytes().map_err(|e| e.to_string())?;
                if let Some(parent) = dest.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir `{}`: {e}", parent.display()))?;
                }
                std::fs::write(dest, normalized)
                    .map_err(|e| format!("write `{}`: {e}", dest.display()))?;
            }
            let live_slots = match (spec.mode, spec.preset.as_ref()) {
                (PageViewMode::Preset, Some(p)) => {
                    let filter = LivePaneFilter::default();
                    LayoutPreset::for_tab(p.kind)
                        .panes
                        .into_iter()
                        .filter(|pane| filter.is_live(*pane))
                        .map(|pane| pane.id.as_str().to_owned())
                        .collect::<Vec<_>>()
                }
                _ => Vec::new(),
            };
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "schema_version": spec.schema_version,
                    "mode": spec.mode,
                    "live_slots": live_slots,
                    "written": out_path.as_ref().map(|p| p.display().to_string()),
                })
            );
            Ok(())
        }
        _ => Err("usage: zenpi layout <export [preset|freeform|dashboard] | import <file> [--out <dest>]>".to_owned()),
    }
}

fn cmd_dag(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) != Some("snapshot") {
        return Err(
            "usage: zenpi dag snapshot [--project <dir>] [--json] [--logical-only]".to_owned(),
        );
    }
    let mut project = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut as_json = false;
    let mut logical_only = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--logical-only" => logical_only = true,
            "--project" => {
                i += 1;
                let dir = args
                    .get(i)
                    .ok_or_else(|| "--project requires a directory".to_owned())?;
                project = PathBuf::from(dir);
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
        i += 1;
    }
    let generated_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);
    let snap = discover_project_agent_graph(&project, generated_ms, Vec::new(), Vec::new());
    if as_json {
        let bytes = to_json_bytes(&snap).map_err(|e| e.to_string())?;
        print!("{}", String::from_utf8_lossy(&bytes));
    } else {
        let opts = if logical_only {
            PartitionOptions::logical_only()
        } else {
            PartitionOptions::default()
        };
        let part = partition_agent_graph_with_options(&snap, &opts);
        println!(
            "zenpi dag snapshot: {} agents ({} independent cards, {} DAG clusters)",
            snap.agents.len(),
            part.independent_cards.len(),
            part.dag_clusters.len()
        );
    }
    Ok(())
}

fn load_optional_ssh_config(explicit: Option<&Path>) -> Result<SshConfig, String> {
    if let Some(path) = explicit {
        return load_ssh_config(path).map_err(|e| format!("ssh config `{}`: {e}", path.display()));
    }
    if let Ok(home) = std::env::var("HOME") {
        let default_path = PathBuf::from(home).join(".ssh/config");
        if default_path.is_file()
            && let Ok(cfg) = load_ssh_config(&default_path)
        {
            return Ok(cfg);
        }
    }
    Ok(SshConfig::default())
}

fn cmd_ssh(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("attach") => {
            let mut target: Option<&str> = None;
            let mut config_path: Option<PathBuf> = None;
            let mut exec_live = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--dry-run" => exec_live = false,
                    "--exec" => exec_live = true,
                    "--config" => {
                        i += 1;
                        let p = args
                            .get(i)
                            .ok_or_else(|| "--config requires a path".to_owned())?;
                        config_path = Some(PathBuf::from(p));
                    }
                    flag if flag.starts_with('-') => return Err(format!("unknown flag `{flag}`")),
                    pos => {
                        if target.is_some() {
                            return Err(format!("unexpected extra argument `{pos}`"));
                        }
                        target = Some(pos);
                    }
                }
                i += 1;
            }
            let target = target.ok_or_else(|| {
                "usage: zenpi ssh attach <[user@]host[:port]> [--config <path>] [--dry-run|--exec]"
                    .to_owned()
            })?;
            let (cli_user, host_port) = match target.rsplit_once('@') {
                Some((u, hp)) => {
                    if u.is_empty() {
                        return Err("invalid ssh user ``".to_owned());
                    }
                    (Some(u.to_owned()), hp)
                }
                None => (None, target),
            };
            let (alias_or_host, cli_port) = parse_ssh_host_port_opt(host_port)?;
            if !zenpi::ssh::ssh_word_safe(&alias_or_host) {
                return Err(format!("invalid ssh host `{alias_or_host}`"));
            }
            if let Some(u) = &cli_user
                && !zenpi::ssh::ssh_word_safe(u)
            {
                return Err(format!("invalid ssh user `{u}`"));
            }
            let cfg = load_optional_ssh_config(config_path.as_deref())?;
            let mut resolved: ResolvedHost = cfg.resolve(&alias_or_host);
            if let Some(u) = cli_user {
                resolved.user = Some(u);
            }
            if let Some(p) = cli_port {
                resolved.port = p;
            }
            let jump_chain = cfg.resolve_jump_chain(&resolved)?;
            let opts = SshInvocationOptions::default();
            let argv = build_ssh_argv(&resolved, &opts, None).map_err(|e| e.to_string())?;
            if exec_live {
                let status = Command::new(&argv[0])
                    .args(&argv[1..])
                    .status()
                    .map_err(|e| format!("spawn ssh: {e}"))?;
                if !status.success() {
                    return Err(format!("ssh exited with status {status}"));
                }
                return Ok(());
            }
            let jump_aliases: Vec<String> = jump_chain.iter().map(|h| h.alias.clone()).collect();
            let identities: Vec<String> = resolved
                .identity_files
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "alias": resolved.alias,
                    "hostname": resolved.hostname,
                    "user": resolved.user,
                    "port": resolved.port,
                    "proxy_jump": resolved.proxy_jump,
                    "jump_chain": jump_aliases,
                    "identity_files": identities,
                    "argv": argv,
                })
            );
            Ok(())
        }
        Some("recover") => {
            let mut path: Option<&str> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--dry-run" | "--resume-jsonl" => {}
                    flag if flag.starts_with('-') => return Err(format!("unknown flag `{flag}`")),
                    pos => {
                        if path.is_some() {
                            return Err(format!("unexpected extra argument `{pos}`"));
                        }
                        path = Some(pos);
                    }
                }
                i += 1;
            }
            let path = path.ok_or_else(|| {
                "usage: zenpi ssh recover <checkpoint.json> [--dry-run]".to_owned()
            })?;
            let cp = load_checkpoint(Path::new(path)).map_err(|e| e.to_string())?;
            let retired_goals_skipped = cp
                .headless_last_sequence
                .keys()
                .filter(|k| is_retired_goal_cursor_key(k))
                .count();
            let restorer = SceneRestorer::default();
            let plan = restorer
                .plan_from_checkpoint(&cp, None, &BTreeMap::new(), &BTreeSet::new())
                .map_err(|e| e.to_string())?;
            let mut resume_frames = Vec::with_capacity(plan.agent_resumes.len());
            for resume in &plan.agent_resumes {
                let frame = build_remote_resume_request(resume.from_sequence)
                    .map_err(|e| e.to_string())?;
                resume_frames.push(serde_json::json!({
                    "agent_id": resume.agent_id,
                    "from_sequence": resume.from_sequence,
                    "jsonl": frame.trim_end(),
                }));
            }
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "workspace": plan.workspace.workspace_id,
                    "pty_reattach": plan.pty_actions.len(),
                    "agent_resumes": plan.agent_resumes.len(),
                    "retired_goals_skipped": retired_goals_skipped,
                    "resume_frames": resume_frames,
                })
            );
            Ok(())
        }
        _ => Err("usage: zenpi ssh <attach <target> [--config <path>] [--dry-run|--exec] | recover <checkpoint.json>>".to_owned()),
    }
}

fn parse_nonzero_ssh_port(raw: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| format!("invalid ssh port `{raw}`"))?;
    if port == 0 {
        return Err("invalid ssh port `0`: must be between 1 and 65535".to_owned());
    }
    Ok(port)
}

fn parse_ssh_host_port_opt(host_port: &str) -> Result<(String, Option<u16>), String> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| format!("unterminated IPv6 host `{host_port}`"))?;
        if host.is_empty() {
            return Err(format!("invalid ssh host `{host_port}`"));
        }
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(parse_nonzero_ssh_port(p)?)
        } else {
            return Err(format!("invalid ssh host/port `{host_port}`"));
        };
        Ok((host.to_owned(), port))
    } else if let Some((host, p)) = host_port.split_once(':') {
        if p.contains(':') {
            return Err(format!("IPv6 host must be bracketed: `{host_port}`"));
        }
        Ok((host.to_owned(), Some(parse_nonzero_ssh_port(p)?)))
    } else {
        Ok((host_port.to_owned(), None))
    }
}
