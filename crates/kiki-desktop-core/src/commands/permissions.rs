//! The pages of the system settings where the user lets the app do something.

use serde::{Deserialize, Serialize};

use crate::skydive_oauth::{browser_command, browser_launch_disabled, started};

/// What the system asks the user about before an app may do it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPermission {
    /// Following the keyboard and mouse: every global shortcut needs it.
    InputMonitoring,
    /// Moving the mouse and typing.
    Accessibility,
    ScreenRecording,
    Microphone,
}

impl SystemPermission {
    /// As the system settings call it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::InputMonitoring => "输入监控",
            Self::Accessibility => "辅助功能",
            Self::ScreenRecording => "屏幕录制",
            Self::Microphone => "麦克风",
        }
    }
}

/// Opens the page of the system settings where the user allows `permission`.
///
/// # Errors
/// This system has no such page, or it did not open.
pub async fn open_permission_page(permission: SystemPermission) -> Result<(), String> {
    let show = move || {
        open_page(permission, std::env::consts::OS, browser_launch_disabled(), |url| {
            started(browser_command(url))
        })
    };
    tokio::task::spawn_blocking(show)
        .await
        .map_err(|err| format!("打开系统设置的任务异常：{err}"))?
}

fn open_page(
    permission: SystemPermission,
    os: &str,
    disabled: bool,
    open: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    use SystemPermission::{Accessibility, InputMonitoring, Microphone, ScreenRecording};

    let name = permission.label();
    let (url, by_hand) = match (os, permission) {
        ("macos", _) => {
            let anchor = match permission {
                InputMonitoring => "Privacy_ListenEvent",
                Accessibility => "Privacy_Accessibility",
                ScreenRecording => "Privacy_ScreenCapture",
                Microphone => "Privacy_Microphone",
            };
            (
                format!("x-apple.systempreferences:com.apple.preference.security?{anchor}"),
                format!("系统设置 → 隐私与安全性 → {name}"),
            )
        }
        ("windows", Microphone) => (
            "ms-settings:privacy-microphone".to_owned(),
            "设置 → 隐私和安全性 → 麦克风".to_owned(),
        ),
        ("windows", _) => return Err(format!("Windows 不需要单独允许「{name}」，没有要打开的设置页。")),
        _ => return Err(format!("这个系统没有统一的「{name}」设置页，请在桌面环境的设置里查找。")),
    };
    if disabled {
        return Err(format!("已设置为不自动打开系统页面，请自己打开「{by_hand}」。"));
    }
    open(&url).map_err(|_| format!("没能打开系统设置，请自己打开「{by_hand}」。"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [SystemPermission; 4] = [
        SystemPermission::InputMonitoring,
        SystemPermission::Accessibility,
        SystemPermission::ScreenRecording,
        SystemPermission::Microphone,
    ];

    /// What is opened, without opening it.
    fn page(permission: SystemPermission, os: &str) -> Result<String, String> {
        let mut opened = None;
        open_page(permission, os, false, |url| {
            opened = Some(url.to_owned());
            Ok(())
        })?;
        Ok(opened.expect("opened"))
    }

    #[test]
    fn each_permission_has_its_page_where_the_system_asks_for_it() {
        let pages: Vec<_> = ALL.map(|permission| page(permission, "macos").expect("a page")).into();
        assert_eq!(
            pages,
            ["ListenEvent", "Accessibility", "ScreenCapture", "Microphone"]
                .map(|anchor| format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{anchor}"))
        );
        assert_eq!(
            page(SystemPermission::Microphone, "windows").as_deref(),
            Ok("ms-settings:privacy-microphone")
        );
        for permission in ALL {
            assert!(page(permission, "linux").is_err());
            if permission != SystemPermission::Microphone {
                assert!(page(permission, "windows").unwrap_err().contains(permission.label()));
            }
        }
    }

    #[test]
    fn a_page_that_does_not_open_is_an_error_that_says_where_it_is() {
        let mut tried = 0;
        let disabled = open_page(SystemPermission::InputMonitoring, "macos", true, |_| {
            tried += 1;
            Ok(())
        });
        assert!(disabled.unwrap_err().contains("隐私与安全性 → 输入监控"));
        assert_eq!(tried, 0);

        let failed = open_page(SystemPermission::Microphone, "windows", false, |_| Err("browser".to_owned()));
        assert!(failed.unwrap_err().contains("麦克风"));
    }
}
