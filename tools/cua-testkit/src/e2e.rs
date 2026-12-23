// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-testkit/src/e2e.rs:20-81)
// DriverRoute ported from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-testkit/src/e2e.rs:113-146)
// ExperimentVerdict / ExperimentReport are the sanitized evidence extension.

//! Typed E2E contracts and sanitized JSON evidence records for Windows discriminant experiments.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            compile_error!("unsupported E2E platform")
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Linux => "linux",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayServer {
    Win32,
    Quartz,
    X11,
    Wayland,
}

impl DisplayServer {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Win32
        }
        #[cfg(target_os = "macos")]
        {
            Self::Quartz
        }
        #[cfg(target_os = "linux")]
        {
            match std::env::var("XDG_SESSION_TYPE")
                .unwrap_or_else(|_| "x11".to_owned())
                .to_ascii_lowercase()
                .as_str()
            {
                "wayland" => Self::Wayland,
                _ => Self::X11,
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            compile_error!("unsupported E2E display server")
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Win32 => "win32",
            Self::Quartz => "quartz",
            Self::X11 => "x11",
            Self::Wayland => "wayland",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Targeting {
    Ax,
    Px,
    Page,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Background,
    Foreground,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Window,
    Desktop,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverRoute {
    CaptureScopeGate,
    AxRead,
    WindowState,
    UiaInvoke,
    UiaToggle,
    UiaSelection,
    UiaExpandCollapse,
    UiaValue,
    UiaRangeValue,
    UiaScroll,
    PostMessage,
    WindowsTargetedInjection,
    WindowsSendInput,
    WindowsShellExecute,
    WindowsPrintWindow,
    WindowsOverlay,
    MacosAxAction,
    MacosAxValue,
    MacosCgEventPid,
    MacosCgEventHid,
    LinuxAtSpiAction,
    LinuxAtSpiValue,
    LinuxXSendEvent,
    LinuxXTest,
    LinuxLibei,
    LinuxWaylandVirtualPointer,
    LinuxCuaCompositorInject,
    LinuxHyprlandIsolatedInput,
    Cdp,
    Composite,
}

/// Verdict of one discriminant experiment. Only real host observations may produce `Pass`;
/// a missing host or unavailable capability is `Gap`, never `Pass` (EXECUTION_PLAN §4 check #10).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentVerdict {
    Pass,
    Fail,
    Gap,
}

impl ExperimentVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Gap => "gap",
        }
    }
}

/// One named assertion inside an experiment report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssertionRecord {
    pub name: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AssertionRecord {
    pub fn new(name: impl Into<String>, passed: bool) -> Self {
        Self {
            name: name.into(),
            passed,
            expected: None,
            observed: None,
            detail: None,
        }
    }

    pub fn expected(mut self, expected: impl Into<Value>) -> Self {
        self.expected = Some(expected.into());
        self
    }

    pub fn observed(mut self, observed: impl Into<Value>) -> Self {
        self.observed = Some(observed.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Sanitized JSON evidence record for one discriminant experiment.
///
/// Contains no user home paths, credentials, clipboard contents, or other host secrets: only
/// case identifiers, fixture geometry/state, assertion outcomes, and relative artifact names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentReport {
    pub case_id: String,
    pub host_os: String,
    pub started_utc: String,
    pub status: ExperimentVerdict,
    pub inputs: Value,
    pub independent_readback: Value,
    pub assertions: Vec<AssertionRecord>,
    pub artifacts: Vec<String>,
}

/// Builder that derives `status` from assertions and an optional gap reason.
#[derive(Clone, Debug)]
pub struct ExperimentReportBuilder {
    case_id: String,
    host_os: String,
    started_utc: String,
    inputs: Value,
    independent_readback: Value,
    assertions: Vec<AssertionRecord>,
    artifacts: Vec<String>,
    gap_reason: Option<String>,
}

impl ExperimentReportBuilder {
    pub fn new(case_id: impl Into<String>) -> Self {
        Self {
            case_id: case_id.into(),
            host_os: Platform::current().as_str().to_owned(),
            started_utc: utc_now(),
            inputs: Value::Null,
            independent_readback: Value::Null,
            assertions: Vec::new(),
            artifacts: Vec::new(),
            gap_reason: None,
        }
    }

    pub fn inputs(&mut self, inputs: impl Into<Value>) -> &mut Self {
        self.inputs = inputs.into();
        self
    }

    pub fn readback(&mut self, readback: impl Into<Value>) -> &mut Self {
        self.independent_readback = readback.into();
        self
    }

    pub fn assertion(&mut self, assertion: AssertionRecord) -> &mut Self {
        self.assertions.push(assertion);
        self
    }

    pub fn assertions(&mut self, assertions: impl IntoIterator<Item = AssertionRecord>) -> &mut Self {
        self.assertions.extend(assertions);
        self
    }

    pub fn artifact(&mut self, artifact: impl Into<String>) -> &mut Self {
        self.artifacts.push(artifact.into());
        self
    }

    pub fn artifacts(&mut self, artifacts: impl IntoIterator<Item = String>) -> &mut Self {
        self.artifacts.extend(artifacts);
        self
    }

    /// Marks the whole run as `Gap` because the host or a required capability is unavailable.
    pub fn gap_reason(&mut self, reason: impl Into<String>) -> &mut Self {
        self.gap_reason = Some(reason.into());
        self
    }

    pub fn finish(self) -> ExperimentReport {
        let status = if self.gap_reason.is_some() {
            ExperimentVerdict::Gap
        } else if !self.assertions.is_empty() && self.assertions.iter().all(|assertion| assertion.passed) {
            ExperimentVerdict::Pass
        } else {
            ExperimentVerdict::Fail
        };
        ExperimentReport {
            case_id: self.case_id,
            host_os: self.host_os,
            started_utc: self.started_utc,
            status,
            inputs: self.inputs,
            independent_readback: self.independent_readback,
            assertions: self.assertions,
            artifacts: self.artifacts,
        }
    }
}

pub fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    format_unix_utc(secs)
}

/// Formats Unix seconds as `YYYY-MM-DDTHH:MM:SSZ` without a calendar dependency.
pub fn format_unix_utc(unix_seconds: u64) -> String {
    let days = (unix_seconds / 86_400) as i64;
    let seconds_of_day = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn donor_enums_serialize_snake_case() {
        let cases = [
            (serde_json::to_value(Platform::Windows).unwrap(), json!("windows")),
            (serde_json::to_value(Platform::Macos).unwrap(), json!("macos")),
            (serde_json::to_value(DisplayServer::Win32).unwrap(), json!("win32")),
            (serde_json::to_value(Targeting::Ax).unwrap(), json!("ax")),
            (
                serde_json::to_value(Targeting::NotApplicable).unwrap(),
                json!("not_applicable"),
            ),
            (serde_json::to_value(Delivery::Background).unwrap(), json!("background")),
            (serde_json::to_value(Delivery::Foreground).unwrap(), json!("foreground")),
            (serde_json::to_value(Scope::Window).unwrap(), json!("window")),
            (serde_json::to_value(Scope::Desktop).unwrap(), json!("desktop")),
            (
                serde_json::to_value(Scope::NotApplicable).unwrap(),
                json!("not_applicable"),
            ),
            (
                serde_json::to_value(DriverRoute::UiaInvoke).unwrap(),
                json!("uia_invoke"),
            ),
            (serde_json::to_value(DriverRoute::UiaValue).unwrap(), json!("uia_value")),
            (
                serde_json::to_value(DriverRoute::WindowsTargetedInjection).unwrap(),
                json!("windows_targeted_injection"),
            ),
            (
                serde_json::to_value(DriverRoute::WindowsSendInput).unwrap(),
                json!("windows_send_input"),
            ),
            (
                serde_json::to_value(DriverRoute::WindowsPrintWindow).unwrap(),
                json!("windows_print_window"),
            ),
            (serde_json::to_value(DriverRoute::Cdp).unwrap(), json!("cdp")),
            (serde_json::to_value(ExperimentVerdict::Pass).unwrap(), json!("pass")),
            (serde_json::to_value(ExperimentVerdict::Fail).unwrap(), json!("fail")),
            (serde_json::to_value(ExperimentVerdict::Gap).unwrap(), json!("gap")),
        ];
        for (actual, expected) in cases {
            assert_eq!(actual, expected);
        }
        // Round-trip every DriverRoute variant so the ported enum stays complete.
        for route in [
            DriverRoute::CaptureScopeGate,
            DriverRoute::AxRead,
            DriverRoute::WindowState,
            DriverRoute::UiaInvoke,
            DriverRoute::UiaToggle,
            DriverRoute::UiaSelection,
            DriverRoute::UiaExpandCollapse,
            DriverRoute::UiaValue,
            DriverRoute::UiaRangeValue,
            DriverRoute::UiaScroll,
            DriverRoute::PostMessage,
            DriverRoute::WindowsTargetedInjection,
            DriverRoute::WindowsSendInput,
            DriverRoute::WindowsShellExecute,
            DriverRoute::WindowsPrintWindow,
            DriverRoute::WindowsOverlay,
            DriverRoute::MacosAxAction,
            DriverRoute::MacosAxValue,
            DriverRoute::MacosCgEventPid,
            DriverRoute::MacosCgEventHid,
            DriverRoute::LinuxAtSpiAction,
            DriverRoute::LinuxAtSpiValue,
            DriverRoute::LinuxXSendEvent,
            DriverRoute::LinuxXTest,
            DriverRoute::LinuxLibei,
            DriverRoute::LinuxWaylandVirtualPointer,
            DriverRoute::LinuxCuaCompositorInject,
            DriverRoute::LinuxHyprlandIsolatedInput,
            DriverRoute::Cdp,
            DriverRoute::Composite,
        ] {
            let encoded = serde_json::to_string(&route).unwrap();
            let decoded: DriverRoute = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, route);
        }
    }

    #[test]
    fn utc_formatter_matches_known_instants() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap day.
        assert_eq!(format_unix_utc(1_709_164_800), "2024-02-29T00:00:00Z");
        let now = utc_now();
        assert_eq!(now.len(), 20);
        assert!(now.ends_with('Z'));
    }

    #[test]
    fn report_json_has_contract_fields_and_roundtrips() {
        let mut builder = ExperimentReportBuilder::new("exp-unit-serialization");
        builder
            .inputs(json!({ "payload": "FORM_B_BG_SAVE_PAYLOAD_2026" }))
            .readback(json!({ "save_text": "FORM_B_BG_SAVE_PAYLOAD_2026" }))
            .assertion(
                AssertionRecord::new("save_text_matches", true)
                    .expected(json!("FORM_B_BG_SAVE_PAYLOAD_2026"))
                    .observed(json!("FORM_B_BG_SAVE_PAYLOAD_2026")),
            )
            .artifact("exp-unit/report.json");
        let report = builder.finish();
        assert_eq!(report.status, ExperimentVerdict::Pass);

        let value = serde_json::to_value(&report).unwrap();
        let object = value.as_object().unwrap();
        for key in [
            "case_id",
            "host_os",
            "started_utc",
            "status",
            "inputs",
            "independent_readback",
            "assertions",
            "artifacts",
        ] {
            assert!(object.contains_key(key), "missing report key {key}");
        }
        assert_eq!(object.len(), 8);
        assert_eq!(value["status"], json!("pass"));

        let decoded: ExperimentReport = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, report);
    }

    #[test]
    fn failed_assertion_marks_report_fail() {
        let mut builder = ExperimentReportBuilder::new("exp-fail");
        builder
            .assertion(AssertionRecord::new("ok", true))
            .assertion(AssertionRecord::new("pullback_free", false));
        assert_eq!(builder.finish().status, ExperimentVerdict::Fail);
    }

    #[test]
    fn gap_reason_overrides_assertions_and_empty_assertions_are_not_pass() {
        let mut builder = ExperimentReportBuilder::new("exp-gap");
        builder
            .assertion(AssertionRecord::new("ok", true))
            .gap_reason("no interactive desktop");
        assert_eq!(builder.finish().status, ExperimentVerdict::Gap);

        let empty = ExperimentReportBuilder::new("exp-empty").finish();
        assert_eq!(empty.status, ExperimentVerdict::Fail);
    }
}
