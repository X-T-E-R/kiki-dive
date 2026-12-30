//! What the page shows of the devices around this machine, and how what it saves
//! is named.

use std::collections::BTreeMap;

use kiki_dive_runtime::config::{McpServerEntryConfig, TargetDeviceConfig, TargetDeviceKind};
use kiki_desktop_core::commands::{
    DeviceReadiness, DeviceReport, McpConnectionReport, McpConnectionState, McpToolNoticeKind,
    TargetCapabilities, TargetKind,
};
use nsh_core::prelude::*;

use crate::ui::Tone;

/// A device's row: what was found of it, under the name the user gave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub report: DeviceReport,
    /// Whether anyone looked for it since it was kept.
    pub looked_for: bool,
}

impl Device {
    /// How it is, and in what color.
    pub fn state(&self) -> (&'static str, Tone) {
        if !self.looked_for {
            return ("未检测", Tone::Neutral);
        }
        match self.report.readiness {
            DeviceReadiness::Ready => ("可以使用", Tone::Ok),
            DeviceReadiness::NeedsPerson => ("需要你处理", Tone::Warn),
            DeviceReadiness::ViaLocalDesktop => ("远程窗口已打开", Tone::Teal),
            DeviceReadiness::NotConnected => ("未连接", Tone::Neutral),
            DeviceReadiness::Offline => ("不在线", Tone::Neutral),
            DeviceReadiness::Unsupported => ("不支持", Tone::Neutral),
        }
    }

    /// Whether `connect_wireless_phone` may bring it back.
    pub fn can_reconnect(&self) -> bool {
        self.looked_for && self.report.wireless && self.report.readiness == DeviceReadiness::NotConnected
    }

    /// Where it is, and why the assistant cannot work it now.
    pub fn about(&self) -> Option<String> {
        let about: Vec<&str> = [&self.report.address, &self.report.reason]
            .into_iter()
            .filter_map(|part| part.as_deref())
            .collect();
        (!about.is_empty()).then(|| about.join(" · "))
    }
}

type Kept = BTreeMap<String, TargetDeviceConfig>;

fn kind_of(device: &TargetDeviceConfig) -> TargetKind {
    match device.kind {
        TargetDeviceKind::Android => TargetKind::AndroidPhone,
        TargetDeviceKind::Remote => TargetKind::RemoteDesktop,
        TargetDeviceKind::Isolated => TargetKind::IsolatedSeat,
    }
}

/// Where a kept device is, by what the backend looks for it.
fn address_of(device: &TargetDeviceConfig) -> Option<&str> {
    let address = device.resource_id.as_deref().or(device.serial.as_deref())?;
    Some(address.trim()).filter(|address| !address.is_empty())
}

/// The kept device of `kind` at `address`.
pub fn kept_at<'a>(
    kept: &'a Kept,
    kind: TargetKind,
    address: &str,
) -> Option<(&'a String, &'a TargetDeviceConfig)> {
    kept.iter()
        .find(|(_, device)| kind_of(device) == kind && address_of(device) == Some(address))
}

/// The phones, or the computers: what was found, or until then what the user
/// keeps. A device kept or let go since anyone looked follows `kept`.
pub fn devices(found: Option<&[DeviceReport]>, kept: &Kept, phones: bool) -> Vec<Device> {
    let wanted = |kind: TargetKind| (kind == TargetKind::AndroidPhone) == phones;
    let mut rows: Vec<Device> = Vec::new();
    for report in found.unwrap_or_default().iter().filter(|r| wanted(r.kind)) {
        let own = if report.saved {
            kept.get_key_value(&report.id)
        } else {
            let address = report.address.as_deref();
            address.and_then(|address| kept_at(kept, report.kind, address))
        };
        let mut report = report.clone();
        match own {
            Some((id, device)) => {
                report.id.clone_from(id);
                report.label.clone_from(&device.label);
                report.saved = true;
            }
            None if report.saved => continue,
            None => {}
        }
        // One kept at another address since is found at both.
        if rows.iter().any(|row| row.report.id == report.id) {
            continue;
        }
        rows.push(Device { report, looked_for: true });
    }
    for (id, device) in kept.iter().filter(|(_, device)| wanted(kind_of(device))) {
        if rows.iter().any(|row| row.report.id == *id) {
            continue;
        }
        rows.push(Device {
            report: DeviceReport {
                id: id.clone(),
                kind: kind_of(device),
                label: device.label.clone(),
                saved: true,
                readiness: DeviceReadiness::NotConnected,
                reason: None,
                capabilities: TargetCapabilities::default(),
                address: address_of(device).map(str::to_owned),
                paired_id: None,
                wireless: false,
            },
            looked_for: false,
        });
    }
    rows
}

/// `text` as part of an id: its ASCII letters and digits, dashes between.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        // The runtime takes ids of 32 bytes; a number may follow.
        if out.len() == 24 {
            break;
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// `base`, or `base` with the first number that makes it `free`.
pub fn unused(base: &str, free: impl Fn(&str) -> bool) -> String {
    if free(base) {
        return base.to_owned();
    }
    (2_u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| free(id))
        .unwrap_or_default()
}

/// A piece of a stored key's name.
fn key_part(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect()
}

/// The name the key of server `id` is stored under. `variable` is the
/// environment variable it goes in, for a server that is a local process.
/// Without one it is the name the backend gives `mcp:<id>`.
pub fn key_name(id: &str, variable: Option<&str>) -> String {
    let id = key_part(id);
    match variable {
        Some(variable) => format!("MCP_{id}_{}", key_part(variable)),
        None if id.starts_with(|c: char| c.is_ascii_digit()) => format!("MCP__{id}_API_KEY"),
        None => format!("MCP_{id}_API_KEY"),
    }
}

/// The stored keys only server `id` uses, which go with it. A name from another
/// hand may be used elsewhere and stays.
pub fn own_keys(id: &str, server: &McpServerEntryConfig) -> Vec<String> {
    let prefix = format!("MCP_{}_", key_part(id));
    server
        .credential_ref
        .iter()
        .filter(|name| **name == key_name(id, None))
        .chain(server.env_refs.values().filter(|name| name.starts_with(&prefix)))
        .cloned()
        .collect()
}

/// An id for a new server called `name`, whose stored keys no other's share.
pub fn server_id(name: &str, servers: &BTreeMap<String, McpServerEntryConfig>) -> String {
    let slug = slug(name);
    let base = if slug.is_empty() { "mcp" } else { &slug };
    unused(base, |id| servers.keys().all(|other| key_part(other) != key_part(id)))
}

/// Whether a process can have an environment variable of that name.
pub fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The words of a command line. Quotes keep spaces in a word; a backslash is
/// itself, as in Windows paths.
///
/// # Errors
/// A quote is left open.
pub fn words(line: &str) -> Result<Vec<String>, &'static str> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for ch in line.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => word.get_or_insert_default().push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            None if ch.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_default().push(ch),
        }
    }
    if quote.is_some() {
        return Err("启动命令里有没有闭合的引号。");
    }
    words.extend(word);
    Ok(words)
}

/// Where a server is, as the user would type it.
pub fn server_place(server: &McpServerEntryConfig) -> String {
    if let Some(url) = &server.url {
        return url.clone();
    }
    server
        .command
        .iter()
        .chain(&server.args)
        .map(|word| {
            if word.is_empty() || word.contains(char::is_whitespace) {
                format!("\"{word}\"")
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How many tools of a connected server the assistant has.
pub fn tools_of(report: &McpConnectionReport) -> Option<String> {
    if report.state != McpConnectionState::Connected {
        return None;
    }
    let (has, offered) = (report.tool_count, report.discovered_tool_count);
    let left_out = report.notices.iter().filter(|n| n.kind == McpToolNoticeKind::Rejected).count();
    let mut told = format!("可用 {has} 个工具");
    if has != offered {
        told.push_str(&format!("，服务共提供 {offered} 个"));
    }
    if left_out > 0 {
        told.push_str(&format!("，其中 {left_out} 个不能用"));
    }
    Some(told)
}

/// The tools of a server the assistant has under another name, cut short, or not
/// at all.
pub fn notices(report: &McpConnectionReport) -> Vec<String> {
    let told = report.notices.iter().map(|notice| {
        let (tool, detail) = (&notice.tool, &notice.detail);
        match notice.kind {
            McpToolNoticeKind::Renamed => format!("{tool}：在对话里叫 {detail}"),
            McpToolNoticeKind::DescriptionShortened => format!("{tool}：说明太长，只保留了开头"),
            McpToolNoticeKind::Rejected => format!("{tool}：不能用，{detail}"),
        }
    });
    told.collect()
}

/// A version as shown: `v1.2.3` where it is only a number.
pub fn version(text: &str) -> SharedString {
    let text = text.trim();
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{text}").into()
    } else {
        text.to_owned().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(id: &str, kind: TargetKind, address: &str, saved: bool) -> DeviceReport {
        DeviceReport {
            id: id.to_owned(),
            kind,
            label: id.to_owned(),
            saved,
            readiness: DeviceReadiness::Ready,
            reason: None,
            capabilities: TargetCapabilities::default(),
            address: Some(address.to_owned()),
            paired_id: None,
            wireless: false,
        }
    }

    fn kept(devices: &[(&str, TargetDeviceKind, &str)]) -> Kept {
        devices
            .iter()
            .map(|(id, kind, address)| {
                let device = TargetDeviceConfig {
                    kind: *kind,
                    label: format!("我的 {id}"),
                    serial: Some((*address).to_owned()),
                    provider: None,
                    resource_id: None,
                    credential_ref: None,
                };
                ((*id).to_owned(), device)
            })
            .collect()
    }

    fn shown(rows: &[Device]) -> Vec<(&str, &str, bool, bool)> {
        rows.iter()
            .map(|r| (&*r.report.id, &*r.report.label, r.report.saved, r.looked_for))
            .collect()
    }

    #[test]
    fn rows_follow_what_is_kept_until_someone_looks_again() {
        let phone = TargetDeviceKind::Android;
        let reports = [
            found("gone", TargetKind::AndroidPhone, "A", true),
            found("android:B", TargetKind::AndroidPhone, "B", false),
            found("android:C", TargetKind::AndroidPhone, "C", false),
            found("uu:1", TargetKind::RemoteDesktop, "B", false),
        ];
        let kept = kept(&[("b", phone, " B "), ("new", phone, "D"), ("pc", TargetDeviceKind::Remote, "E")]);
        assert_eq!(
            shown(&devices(Some(&reports), &kept, true)),
            [
                ("b", "我的 b", true, true),
                ("android:C", "android:C", false, true),
                ("new", "我的 new", true, false),
            ]
        );
        assert_eq!(
            shown(&devices(None, &kept, false)),
            [("pc", "我的 pc", true, false)]
        );
        let moved = [
            found("b", TargetKind::AndroidPhone, "A", true),
            found("android:B", TargetKind::AndroidPhone, "B", false),
        ];
        let rows = devices(Some(&moved), &kept, true);
        assert_eq!(rows.iter().filter(|r| r.report.id == "b").count(), 1);
    }

    #[test]
    fn only_a_wireless_phone_that_was_looked_for_reconnects() {
        let mut row = Device {
            report: DeviceReport {
                readiness: DeviceReadiness::NotConnected,
                wireless: true,
                ..found("p", TargetKind::AndroidPhone, "192.168.1.9:5555", true)
            },
            looked_for: true,
        };
        assert!(row.can_reconnect());
        row.report.readiness = DeviceReadiness::NeedsPerson;
        assert!(!row.can_reconnect());
        row.report.readiness = DeviceReadiness::NotConnected;
        row.looked_for = false;
        assert!(!row.can_reconnect());
        assert_eq!(row.state().0, "未检测");
    }

    #[test]
    fn a_server_says_how_many_of_its_tools_there_are() {
        let report = |state: &str, notices: serde_json::Value| -> McpConnectionReport {
            serde_json::from_value(serde_json::json!({
                "id": "docs", "name": "Docs", "transport": "http", "state": state,
                "tool_count": 3, "discovered_tool_count": 5, "notices": notices,
            }))
            .unwrap()
        };
        let changed = serde_json::json!([
            { "tool": "a", "kind": "renamed", "detail": "mcp__docs__a_1" },
            { "tool": "b", "kind": "description_shortened", "detail": "" },
            { "tool": "c", "kind": "rejected", "detail": "它的参数说明不合要求" },
        ]);
        let connected = report("connected", changed);
        assert_eq!(
            tools_of(&connected).unwrap(),
            "可用 3 个工具，服务共提供 5 个，其中 1 个不能用"
        );
        assert_eq!(
            notices(&connected),
            [
                "a：在对话里叫 mcp__docs__a_1",
                "b：说明太长，只保留了开头",
                "c：不能用，它的参数说明不合要求",
            ]
        );
        // Saved is not connected.
        assert_eq!(tools_of(&report("idle", serde_json::json!([]))), None);
    }

    #[test]
    fn a_command_line_splits_as_typed() {
        assert_eq!(
            words(r#"npx -y "C:\My Files\server.js" --flag='a b' """#).unwrap(),
            ["npx", "-y", r"C:\My Files\server.js", "--flag=a b", ""]
        );
        assert!(words("npx \"open").is_err());
        assert!(words("   ").unwrap().is_empty());
    }

    #[test]
    fn server_ids_and_keys_never_meet() {
        let mut servers = BTreeMap::new();
        assert_eq!(server_id("文档检索", &servers), "mcp");
        servers.insert("git_hub".to_owned(), McpServerEntryConfig::default());
        assert_eq!(server_id("Git Hub", &servers), "git-hub-2");
        assert!(server_id(&"long name ".repeat(9), &servers).len() <= 32);

        let server = McpServerEntryConfig {
            credential_ref: Some(key_name("docs", None)),
            env_refs: BTreeMap::from([
                ("TOKEN".into(), key_name("docs", Some("TOKEN"))),
                ("OPENAI".into(), "OPENAI_API_KEY".into()),
            ]),
            ..Default::default()
        };
        assert_eq!(own_keys("docs", &server), ["MCP_DOCS_API_KEY", "MCP_DOCS_TOKEN"]);
    }
}
