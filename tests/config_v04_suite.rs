use kiki_dive_runtime::{
    config::{
        AppConfig, CredentialsStore, EnvFileStore, KeyRef, ProviderConfig, SecretSource,
        SecretValue, legacy::to_routing_config,
        migrate::{apply_migration, preview_legacy_toml},
    },
    models::{ModelError, ProfileConfig, RoutingConfig},
};
use std::{fs, time::Duration};

const LEGACY: &str = r#"# my routing
[routing]
speech = "disabled"
brain = "fast"
motor = "direct"
verify = "os"

# keep this profile
[profiles.fast]
# adapter note
adapter   = 'deepseek-chat' # keep inline
model = 'deepseek-chat'
api_key_env = 'CARGO_PKG_NAME'
thinking = true
reasoning_effort = "low"

[profiles.unused]
adapter = "openai-compat"
endpoint = "http://localhost:8000/v1"

[verify_roi]
x = -5
y = 6
width = 7
height = 8
"#;

#[test]
fn shared_provider_overrides_only_the_model() {
    let config = AppConfig::from_file("config.example.toml").unwrap();
    let mut app = config.clone();
    app.providers.get_mut("shared").unwrap().api_key_env =
        Some(KeyRef::new("DESKDIVE_V04_UNSET_TEST_KEY").unwrap());
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("env"));
    store
        .store("work", &SecretValue::new("file-sentinel"))
        .unwrap();
    let mut models = vec![];
    for role in ["brain", "verify"] {
        let resolved = app.resolve_role(role, &store).unwrap().unwrap();
        assert_eq!(resolved.source, SecretSource::CredentialsFile);
        assert_eq!(resolved.credential.unwrap().expose(), "file-sentinel");
        assert_eq!(resolved.timeout, Duration::from_secs(60));
        assert_eq!(
            resolved.provider.endpoint,
            config.providers["shared"].endpoint
        );
        models.push(resolved.provider.model.unwrap());
    }
    assert_eq!(models, ["deepseek-chat", "deepseek-reasoner"]);
    let runtime = to_routing_config(&app, Some(&store)).unwrap();
    assert_eq!(
        runtime.profiles[&runtime.routing.verify].adapter,
        "deepseek-chat"
    );
    assert_eq!(
        runtime.profiles[&runtime.routing.brain].model.as_ref(),
        Some(&models[0])
    );
    let text = toml::to_string(&app).unwrap();
    assert!(!text.contains("file-sentinel"));
    assert_eq!(AppConfig::from_toml_str(&text).unwrap(), app);
    assert_eq!(app.providers.len(), 1);
}

#[test]
fn all_roles_share_a_keyless_custom_endpoint() {
    let app = AppConfig::from_toml_str(
        r#"version=1
[providers.gateway]
kind="openai-compat"
model="base"
endpoint="http://localhost:9000/v1"
[routing]
speech="gateway"
brain="gateway"
decide={provider="gateway",model="decider"}
motor="gateway"
verify="gateway"
[control]
model_timeout_secs=42
"#,
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("absent"));
    for role in ["speech", "brain", "decide", "motor", "verify"] {
        let resolved = app.resolve_role(role, &store).unwrap().unwrap();
        assert_eq!(resolved.source, SecretSource::Keyless);
        assert_eq!(resolved.timeout.as_secs(), 42);
        assert_eq!(
            resolved.provider.model.unwrap(),
            if role == "decide" { "decider" } else { "base" }
        );
    }
}

#[test]
fn legacy_file_round_trips_without_an_edit() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("legacy.toml");
    fs::write(&file, LEGACY).unwrap();
    let old = RoutingConfig::from_file(&file).unwrap();
    let app = AppConfig::from_file(&file).unwrap();
    let store = EnvFileStore::new(temp.path().join("missing"));
    let projected = to_routing_config(&app, Some(&store)).unwrap();
    assert_eq!(format!("{old:?}"), format!("{projected:?}"));
    let resolved = app.resolve_role("brain", &store).unwrap().unwrap();
    assert_eq!(
        resolved.provider.endpoint.as_deref(),
        Some(old.profiles["fast"].endpoint_url().unwrap())
    );
    assert_eq!(
        resolved.timeout,
        kiki_dive_runtime::control::ControlConfig::default().model_timeout
    );
    assert_eq!(resolved.source, SecretSource::EnvVar);
    assert_eq!(fs::read_to_string(file).unwrap(), LEGACY);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn migration_preserves_comments_and_checks_preview_at_apply() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, LEGACY).unwrap();
    let preview = preview_legacy_toml(LEGACY).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), LEGACY);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    for text in [
        "# my routing",
        "# keep this profile",
        "# adapter note",
        "kind   = 'deepseek-chat' # keep inline",
        "[control.verify_roi]",
    ] {
        assert!(preview.toml.contains(text), "{text} in {}", preview.toml);
    }
    assert!(
        preview
            .diff
            .starts_with("--- a/config.toml\n+++ b/config.toml\n@@")
    );
    assert!(preview.diff.contains("-[profiles.fast]"));
    assert!(preview.diff.contains("+[providers.fast]"));
    fs::write(&file, format!("{LEGACY}# concurrent edit\n")).unwrap();
    assert!(apply_migration(&file, &preview).is_err());
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .ends_with("# concurrent edit\n")
    );
    fs::write(&file, LEGACY).unwrap();
    let backup = apply_migration(&file, &preview).unwrap().expect("backup");
    assert_eq!(backup.extension().unwrap(), "bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), LEGACY);
    assert_eq!(fs::read_to_string(file).unwrap(), preview.toml);
}

#[test]
fn applying_an_unchanged_migration_keeps_the_file_and_its_only_backup() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, LEGACY).unwrap();
    apply_migration(&file, &preview_legacy_toml(LEGACY).unwrap()).unwrap();
    let migrated = fs::read_to_string(&file).unwrap();
    let preview = preview_legacy_toml(&migrated).unwrap();
    assert!(preview.diff.is_empty());
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(946684800))
        .unwrap();
    let before = fs::metadata(&file).unwrap().modified().unwrap();
    assert_eq!(apply_migration(&file, &preview).unwrap(), None);
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), before);
    assert_eq!(fs::read_to_string(&file).unwrap(), migrated);
    assert_eq!(
        fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "bak")
            })
            .count(),
        1
    );
}

#[test]
fn migration_is_idempotent_and_preserves_named_and_overridden_deciders() {
    let migrated = preview_legacy_toml(LEGACY).unwrap().toml;
    assert_eq!(preview_legacy_toml(&migrated).unwrap().toml, migrated);
    for (route, model) in [
        (r#"{ provider = "shared", model = "risk" }"#, "risk"),
        (r#""shared""#, "base"),
    ] {
        let source = format!(
            r#"version = 1
[routing]
decide = {route} # preserve
brain = {{ provider = "shared", model = "fast" }}
[providers.shared]
kind = "deepseek"
model = "base"
[control]
monitor_id = "secondary"
"#
        );
        let preview = preview_legacy_toml(&source).unwrap();
        assert_eq!(preview.toml, source);
        assert!(preview.diff.is_empty());
        let config = AppConfig::from_toml_str(&preview.toml).unwrap();
        let resolved = config
            .active_provider("decide", &config.routing.decide)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.model.as_deref(), Some(model));
    }
}

#[test]
fn malformed_toml_returns_config_error() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("deskdive.toml");
    let keys = ["a"; 81].join(".");
    fs::write(&file, format!("x = {{ {keys}, b }}\n[c]\n")).unwrap();

    assert!(matches!(
        AppConfig::from_file(&file),
        Err(ModelError::Config(message)) if message == "Invalid configuration TOML"
    ));
}

#[test]
fn reject_bad_references_and_never_serialize_literals() {
    for input in [
        "version=2\n[routing]",
        "[routing]\nbrain='absent'",
        "[routing]\n[providers.a]\nkind='openai'\napi_key_env='sk-abcdefghijklmnopqrstuvwxyz123456'",
    ] {
        assert!(AppConfig::from_toml_str(input).is_err(), "{input}");
    }
    for raw in [
        "sk-proj-secret",
        "Bearer literal",
        "ghp_secret",
        "sk_live_example",
    ] {
        let err = KeyRef::new(raw).unwrap_err();
        assert!(!err.to_string().contains(raw));
        assert!(preview_legacy_toml(&LEGACY.replace("CARGO_PKG_NAME", raw)).is_err());
    }
}

#[test]
fn credentials_precedence_redaction_and_atomic_concurrent_updates() {
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("config/env"));
    let secret = SecretValue::new("secret=123");
    assert_eq!(format!("{secret:?} {secret}"), "[REDACTED] [REDACTED]");
    store.store("account-one", &secret).unwrap();
    let mut p = ProviderConfig {
        kind: "openai-compat".into(),
        api_key_env: Some(KeyRef::new("CARGO_PKG_NAME").unwrap()),
        credential_name: Some(KeyRef::new("account-one").unwrap()),
        ..Default::default()
    };
    let before = fs::read(&store.path).unwrap();
    let (key, source) = store.resolve(&p).unwrap();
    assert_eq!(key.unwrap().expose(), "deskdive");
    assert_eq!(source, SecretSource::EnvVar);
    assert_eq!(before, fs::read(&store.path).unwrap());
    std::thread::scope(|scope| {
        for name in ["account-two", "account-three", "account-four"] {
            let store = &store;
            scope.spawn(move || store.store(name, &SecretValue::new(name)).unwrap());
        }
    });
    p.api_key_env = Some(KeyRef::new("DESKDIVE_V04_UNSET_TEST_KEY").unwrap());
    assert_eq!(store.resolve(&p).unwrap().0.unwrap().expose(), "secret=123");
    store.remove("account-one").unwrap();
    assert!(store.resolve(&p).is_err());
    for name in ["account-two", "account-three", "account-four"] {
        p.credential_name = Some(KeyRef::new(name).unwrap());
        assert_eq!(store.resolve(&p).unwrap().0.unwrap().expose(), name);
    }
    assert!(
        store
            .store("bad", &SecretValue::new("x\nINJECT=y"))
            .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.resolve(&p).is_err());
    }
}

#[test]
fn legacy_named_builtins_and_inline_roi_migrate_without_a_network_endpoint() {
    let source = r#"verify_roi = { x = 1, y = 2, width = 3, height = 4 } # region
[routing]
speech = "disabled"
brain = "disabled"
motor = "direct"
verify = "local_os"
[profiles.local_os]
adapter = "os"
"#;
    let preview = preview_legacy_toml(source).unwrap();
    assert!(preview.toml.contains("# region"));
    let app = AppConfig::from_toml_str(&preview.toml).unwrap();
    let runtime = to_routing_config(&app, None).unwrap();
    assert_eq!(runtime.profiles["local_os"].adapter, "os");
    assert_eq!(runtime.verify_roi.unwrap().width, 3);
}

#[test]
fn env_lookup_permissions_is_v1_decide_and_gemini_probe_url() {
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("env"));
    store
        .store("alpha", &SecretValue::new("v04-secret"))
        .unwrap();
    assert_eq!(
        store.lookup("alpha").unwrap().unwrap().expose(),
        "v04-secret"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.lookup("alpha").is_err());
    }

    let routed = RoutingConfig::from_toml_str("[routing]\ndecide = 'local'\n").unwrap();
    assert_eq!(routed.routing.brain, "disabled");

    let gemini = ProfileConfig {
        adapter: "gemini-live".into(),
        model: None,
        endpoint: Some("wss://generativelanguage.googleapis.com".into()),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
        timeout_secs: None,
        vision_max_edge: None,
    };
    assert!(gemini.probe_url().unwrap().path().ends_with(
        "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
    ));
    let wrong_scheme = ProfileConfig {
        endpoint: Some("https://generativelanguage.googleapis.com".into()),
        ..gemini
    };
    assert!(wrong_scheme.probe_url().is_err());
}

#[test]
fn generic_protocols_require_explicit_model_while_legacy_v03_migrates() {
    for kind in [
        "openai",
        "openai-compat",
        "openai-compatible",
        "openai-responses",
        "anthropic",
        "gemini-http",
        "ollama",
        "openai-transcribe",
        "cerebras",
    ] {
        let role = if kind == "openai-transcribe" {
            "speech"
        } else {
            "brain"
        };
        let err = AppConfig::from_toml_str(&format!(
            "version = 1\n[routing]\n{role} = 'p'\n[providers.p]\nkind = '{kind}'\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("missing a required 'model' field"),
            "{kind}: {err}"
        );
    }

    // Explicit model on a legacy v0.3 profile continues migrating cleanly.
    let migrated = preview_legacy_toml(
        "[routing]\nspeech='disabled'\nbrain='local'\nmotor='direct'\nverify='os'\n[profiles.local]\nadapter='ollama'\nmodel='qwen3:8b'\n",
    )
    .unwrap();
    let app = AppConfig::from_toml_str(&migrated.toml).unwrap();
    assert_eq!(app.providers["local"].model.as_deref(), Some("qwen3:8b"));
}
