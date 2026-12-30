//! Dual-readback regression for F2: deleting an imported phone entry that carries
//! extra device-store columns (`address`) through the settings persistence path
//! must remove it cleanly in both settings (`load_app_config_lenient`) and
//! `divekit_devices::TomlConfigDeviceStore` with 0 devices and 0 invalid fields.

use std::collections::BTreeMap;

use divekit_devices::{DeviceKind, DeviceStore, SavedDeviceRecord, TargetEndpoint, TomlConfigDeviceStore};

#[test]
fn settings_removal_of_imported_phone_with_address_leaves_zero_devices_in_device_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let store = TomlConfigDeviceStore::for_config_path(config_path.clone());

    store
        .upsert_device(SavedDeviceRecord {
            key: "phone:PHONE_R1".to_owned(),
            table_key: Some("phone_r1".to_owned()),
            kind: DeviceKind::AndroidPhone,
            label: "Phone R1".to_owned(),
            serial: Some("PHONE_R1".to_owned()),
            provider: Some("adb".to_owned()),
            resource_id: Some("phone:PHONE_R1".to_owned()),
            endpoints: vec![TargetEndpoint {
                kind: "android".to_owned(),
                address: "adb:PHONE_R1".to_owned(),
                ssh_host: None,
                route_id: None,
            }],
            metadata: BTreeMap::new(),
        })
        .expect("upsert imported phone");
    assert_eq!(store.load_devices().expect("before device store").len(), 1);

    let before_settings = kiki_dive_runtime::config::load_app_config_lenient(&config_path).expect("before");
    assert_eq!(before_settings.config.targets.devices.len(), 1);
    assert!(before_settings.invalid_fields.is_empty());

    let report = kiki_dive_runtime::config::persist::update_app_config(&config_path, |cfg| {
        cfg.targets.devices.clear();
        vec!["targets.devices.phone_r1".into()]
    })
    .expect("settings delete");
    assert!(report.rejected.is_empty(), "{:?}", report.rejected);
    assert!(report.invalid_fields.is_empty(), "{:?}", report.invalid_fields);

    let after_settings = kiki_dive_runtime::config::load_app_config_lenient(&config_path).expect("after");
    assert!(after_settings.config.targets.devices.is_empty());
    assert!(
        after_settings.invalid_fields.is_empty(),
        "no kind error after delete: {:?}",
        after_settings.invalid_fields
    );

    let after_devices = store.load_devices().expect("after device store");
    assert!(
        after_devices.is_empty(),
        "deleted phone must not revive in TomlConfigDeviceStore: {after_devices:?}"
    );
}

#[test]
fn deleting_selected_phone_preserves_unselected_sibling_missing_label_in_device_store_and_toml() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        concat!(
            "version = 1\n",
            "\n",
            "[targets.devices.phone_r1]\n",
            "kind = \"android\"\n",
            "label = \"Phone R1\"\n",
            "serial = \"PHONE_R1\"\n",
            "provider = \"adb\"\n",
            "resource_id = \"phone:PHONE_R1\"\n",
            "address = \"adb:PHONE_R1\"\n",
            "\n",
            "[targets.devices.spare]\n",
            "# keep spare phone note\n",
            "kind = \"android\"\n",
            "serial = \"SPARE\"\n",
            "provider = \"adb\"\n",
            "resource_id = \"phone:SPARE\"\n",
            "address = \"adb:SPARE\"\n",
        ),
    )
    .expect("seed two phones");

    let store = TomlConfigDeviceStore::for_config_path(config_path.clone());
    let before_devices = store.load_devices().expect("before device store");
    assert_eq!(before_devices.len(), 2, "{before_devices:?}");

    let before_settings = kiki_dive_runtime::config::load_app_config_lenient(&config_path).expect("before");
    assert_eq!(before_settings.config.targets.devices.len(), 1);
    assert!(before_settings.config.targets.devices.contains_key("phone_r1"));
    assert!(
        before_settings
            .invalid_fields
            .iter()
            .any(|f| f.path.starts_with("targets.devices.spare")),
        "{:?}",
        before_settings.invalid_fields
    );

    // Delete only phone_r1 via settings persistence path.
    let report = kiki_dive_runtime::config::persist::update_app_config(&config_path, |cfg| {
        cfg.targets.devices.remove("phone_r1");
        vec!["targets.devices.phone_r1".into()]
    })
    .expect("delete only phone_r1");
    assert!(report.rejected.is_empty(), "{:?}", report.rejected);
    assert!(
        report
            .invalid_fields
            .iter()
            .any(|f| f.path.starts_with("targets.devices.spare")),
        "{:?}",
        report.invalid_fields
    );

    // Raw TOML: phone_r1 completely gone, spare intact with serial, address, and comment.
    let raw = std::fs::read_to_string(&config_path).expect("read config.toml");
    assert!(!raw.contains("phone_r1"), "{raw}");
    assert!(!raw.contains("adb:PHONE_R1"), "{raw}");
    assert!(raw.contains("[targets.devices.spare]"), "{raw}");
    assert!(raw.contains("# keep spare phone note"), "{raw}");
    assert!(raw.contains("serial = \"SPARE\""), "{raw}");
    assert!(raw.contains("address = \"adb:SPARE\""), "{raw}");

    // Independent dual readback: device store drops 2 -> 1 (only phone:SPARE left).
    let after_devices = store.load_devices().expect("after device store");
    assert_eq!(after_devices.len(), 1, "{after_devices:?}");
    assert_eq!(after_devices[0].key, "phone:SPARE");
    assert_eq!(after_devices[0].serial.as_deref(), Some("SPARE"));
    assert_eq!(
        after_devices[0].endpoints.first().map(|e| e.address.as_str()),
        Some("adb:SPARE")
    );

    // Settings lenient reload: 0 valid devices, spare.label error preserved, 0 errors for phone_r1.
    let after_settings = kiki_dive_runtime::config::load_app_config_lenient(&config_path).expect("after");
    assert!(after_settings.config.targets.devices.is_empty());
    assert!(
        after_settings
            .invalid_fields
            .iter()
            .any(|f| f.path.starts_with("targets.devices.spare")),
        "{:?}",
        after_settings.invalid_fields
    );
    assert!(
        after_settings
            .invalid_fields
            .iter()
            .all(|f| !f.path.contains("phone_r1")),
        "{:?}",
        after_settings.invalid_fields
    );
}
