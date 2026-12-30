//! Installing, configuring and removing plugins.

use std::{
    fs,
    path::{Path, PathBuf},
};

use kiki_dive_contract::PluginSettings;

use super::{ConfigChangeReceipt, DesktopAppState, change_config, change_config_impl, load_config_from_dir};
use crate::{
    host::DesktopApp,
    plugins::{Installation, PluginHost, PluginInventory},
    skydive_oauth,
};

pub async fn list_plugins_and_packs(state: &DesktopAppState) -> Result<PluginInventory, String> {
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let cfg = load_config_from_dir(&config_dir).0;
        let host = PluginHost::new(config_dir);
        host.inventory(&cfg.ui.plugins)
    })
    .await
    .map_err(|err| format!("读取插件清单任务异常：{err}"))
}

/// Installs a plugin from a folder or archive and enables it. An installed
/// version stays until the new one is in place. The receipt is that of
/// enabling it.
///
/// # Errors
/// It was not installed, or is installed and could not be enabled.
pub async fn install_plugin_from_path(
    app: &DesktopApp,
    source_path: String,
) -> Result<(Installation, ConfigChangeReceipt), String> {
    let host = PluginHost::new(app.config_dir.clone());
    let installed = tokio::task::spawn_blocking(move || host.install_from_path(Path::new(source_path.trim())))
        .await
        .map_err(|err| format!("安装插件任务异常：{err}"))??;
    let enabled = toggle_plugin(app, &installed.manifest.id, true)
        .await
        .map_err(|err| format!("插件已安装，但没能启用：{err}"))?;
    Ok((installed, enabled))
}

fn check_runnable(app: &DesktopApp, plugin_id: &str) -> Result<(), String> {
    let installed = PluginHost::new(app.config_dir.clone()).inventory(&PluginSettings::default());
    let plugin = installed
        .plugins
        .into_iter()
        .find(|plugin| plugin.id == plugin_id)
        .ok_or("没有找到这个插件，可能已经被移除。")?;
    plugin.problem.map_or(Ok(()), |problem| Err(problem.to_string()))
}

/// Turns a plugin on or off.
///
/// # Errors
/// It cannot run here, with the reason, or the choice was not saved.
pub async fn toggle_plugin(app: &DesktopApp, plugin_id: &str, enabled: bool) -> Result<ConfigChangeReceipt, String> {
    if enabled {
        check_runnable(app, plugin_id)?;
    }
    change_config(app, |cfg| {
        let plugins = &mut cfg.ui.plugins.enabled_plugins;
        plugins.retain(|id| id != plugin_id);
        if enabled {
            plugins.push(plugin_id.to_owned());
        }
        Ok(())
    })
    .await
}

/// Removes a plugin with its settings, or a folder that holds no readable one.
///
/// # Errors
/// Nothing was removed; or it is turned off, and its files are still there.
pub async fn uninstall_plugin(app: &DesktopApp, plugin_id: &str) -> Result<ConfigChangeReceipt, String> {
    // Not `change_config`: a removal that failed must not be saved later.
    let receipt = change_config_impl(app, Some(app), |cfg| {
        cfg.ui.plugins.enabled_plugins.retain(|id| id != plugin_id);
        cfg.ui.plugins.plugin_configs.remove(plugin_id);
        Ok(())
    })
    .await
    .map_err(|err| format!("插件没有移除：{err}"))?;
    let host = PluginHost::new(app.config_dir.clone());
    let id = plugin_id.to_owned();
    tokio::task::spawn_blocking(move || host.uninstall(&id))
        .await
        .map_err(|err| format!("移除插件任务异常：{err}"))?
        .map_err(|err| format!("插件已停用，但文件没有删掉：{err}"))?;
    Ok(receipt)
}

/// Turns off every plugin and UI pack.
pub async fn restore_default_native_hud(app: &DesktopApp) -> Result<ConfigChangeReceipt, String> {
    change_config(app, |cfg| {
        cfg.ui.plugins.active_ui_pack = None;
        cfg.ui.plugins.enabled_plugins.clear();
        Ok(())
    })
    .await
}

fn open_plugins_directory_in_dir(config_dir: &Path, plugins_dir: Option<String>) -> Result<(), String> {
    let dir = plugins_dir
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir.join("plugins"));
    let display = dir.to_string_lossy();
    if display.chars().any(char::is_control) {
        return Err("插件目录路径无效。".to_owned());
    }
    fs::create_dir_all(&dir).map_err(|err| format!("创建插件目录失败（{}）", err.kind()))?;
    if skydive_oauth::browser_launch_disabled() {
        return Err("当前环境已通过 RUSTCUA_NO_BROWSER 禁用打开外部目录。".to_owned());
    }
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(&dir);
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut cmd = std::process::Command::new("open");
        cmd.arg(&dir);
        cmd
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut command = {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&dir);
        cmd
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|_| "无法打开插件目录，请手动前往该目录。".to_owned())
}

pub fn open_plugins_directory_impl(state: &DesktopAppState, plugins_dir: Option<String>) -> Result<(), String> {
    open_plugins_directory_in_dir(&state.config_dir, plugins_dir)
}

pub async fn open_plugins_directory(state: &DesktopAppState, plugins_dir: Option<String>) -> Result<(), String> {
    let config_dir = state.config_dir.clone();
    tokio::task::spawn_blocking(move || open_plugins_directory_in_dir(&config_dir, plugins_dir))
        .await
        .map_err(|err| format!("打开插件目录任务异常：{err}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_app;

    const EXAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/plugins/mech-keyhud");
    const ID: &str = "community.mech-keyhud";

    #[tokio::test]
    async fn uninstall_plugin_removes_directory_and_config_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let (installed, receipt) = install_plugin_from_path(&app, EXAMPLE.to_owned())
            .await
            .expect("install");
        assert_eq!((installed.manifest.id.as_str(), installed.replaced), (ID, None));
        assert_eq!(receipt.snapshot.config.ui.plugins.enabled_plugins, [ID]);
        change_config(&app, |cfg| {
            let values = cfg.ui.plugins.plugin_configs.entry(ID.to_owned()).or_default();
            values.insert("holdMs".to_owned(), serde_json::json!(2_500));
            Ok(())
        })
        .await
        .expect("configure");

        uninstall_plugin(&app, ID).await.expect("uninstall");

        assert!(!app.config_dir.join("plugins").join(ID).exists());
        assert!(
            list_plugins_and_packs(&app)
                .await
                .expect("inventory")
                .plugins
                .is_empty()
        );
        let left = app.load_config().ui.plugins;
        assert!(left.enabled_plugins.is_empty() && left.plugin_configs.is_empty());
    }

    #[tokio::test]
    async fn a_plugin_stays_when_its_removal_cannot_be_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        install_plugin_from_path(&app, EXAMPLE.to_owned())
            .await
            .expect("install");
        let config = app.config_path();
        let good = fs::read(&config).expect("read");
        fs::write(&config, "[ui\nbroken").expect("break");

        uninstall_plugin(&app, ID).await.unwrap_err();

        fs::write(&config, good).expect("mend");
        let inventory = list_plugins_and_packs(&app).await.expect("inventory");
        assert!(inventory.plugins[0].enabled);
    }

    #[tokio::test]
    async fn a_plugin_that_cannot_run_is_not_turned_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let web = app.config_dir.join("plugins").join(ID);
        fs::create_dir_all(&web).expect("mkdir");
        let manifest = fs::read_to_string(Path::new(EXAMPLE).join("manifest.json")).expect("read");
        fs::write(web.join("manifest.json"), manifest.replace("style-pack", "web-plugin")).expect("write");

        let reason = toggle_plugin(&app, ID, true).await.unwrap_err();

        assert!(reason.contains("不支持网页插件"), "{reason}");
        assert!(app.load_config().ui.plugins.enabled_plugins.is_empty());
        toggle_plugin(&app, "nobody", true).await.unwrap_err();
    }
}
