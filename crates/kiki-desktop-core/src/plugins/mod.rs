//! Plugins (`<config_dir>/plugins/<id>/`): which are there, which can run, and
//! putting them in and out.
//!
//! The app draws a plugin's overlay itself from the plugin's description
//! ([`overlay`]). A plugin made for something else, such as a web page, is
//! listed with why it cannot run; it is never enabled and never takes over the
//! built-in hints.

mod events;
mod overlay;

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use divekit_contract::InputFeedbackConfig;
use kiki_dive_contract::{PluginManifest, PluginSettingField, PluginSettings, PluginSlot, RuntimeEventTopic, effective_native_feedback};
use cua_hud_overlay::UiPackLoader;
use tempfile::TempDir;

pub use events::follow_events;
pub use overlay::{KeyHint, KeyHints, is_color, is_modifier_key, key_hint, slider, value_of};

use crate::{
    commands::load_config_from_dir,
    host::{DesktopApp, PluginOverlaySpec},
};
use overlay::Description;

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_PLUGIN_BYTES: u64 = 32 * 1024 * 1024;
const MANIFEST: &str = "manifest.json";

/// Why a plugin cannot be turned on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginProblem {
    /// It needs something this version does not have.
    Unsupported { what: &'static str, why: String },
    /// Its files are missing or wrong.
    Broken(String),
}

impl fmt::Display for PluginProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { what, why } => write!(f, "{what}：{why}"),
            Self::Broken(why) => f.write_str(why),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstalledPlugin {
    /// Its folder's name, and the manifest's id.
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// Never set for a plugin with a problem.
    pub enabled: bool,
    pub problem: Option<PluginProblem>,
    /// The built-in hints it replaces while it is enabled.
    pub replaces: Vec<String>,
    pub fields: Vec<PluginSettingField>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginInventory {
    pub plugins_dir: String,
    pub plugins: Vec<InstalledPlugin>,
    pub ui_packs: Vec<UiPack>,
}

/// Colors for the built-in hints, chosen with `ui.plugins.active_ui_pack`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPack {
    pub id: String,
    pub name: String,
}

/// What installing a package put in place.
#[derive(Clone, Debug, PartialEq)]
pub struct Installation {
    pub manifest: PluginManifest,
    /// The version that was there before, if it could be read.
    pub replaced: Option<String>,
}

/// What to draw for an enabled plugin, and from which events.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginOverlay {
    pub look: KeyHints,
    pub topics: Vec<RuntimeEventTopic>,
    /// The built-in hints it draws instead, for [`follow_events`].
    pub draws: Vec<String>,
}

/// A plugin that can run.
struct Plugin {
    manifest: PluginManifest,
    overlay: Description,
}

pub struct PluginHost {
    config_dir: PathBuf,
}

impl PluginHost {
    #[must_use]
    pub fn new(config_dir: PathBuf) -> Self {
        Self { config_dir }
    }

    #[must_use]
    pub fn plugins_dir(&self) -> PathBuf {
        self.config_dir.join("plugins")
    }

    /// The installed plugins' folders, by name. A folder that starts with a dot
    /// is an installation under way.
    fn installed(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = fs::read_dir(self.plugins_dir()) else {
            return Vec::new();
        };
        let mut found: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path()))
            .filter(|(id, _)| !id.starts_with('.'))
            .collect();
        found.sort();
        found
    }

    #[must_use]
    pub fn inventory(&self, settings: &PluginSettings) -> PluginInventory {
        let plugins = self
            .installed()
            .into_iter()
            .map(|(id, dir)| match read_manifest(&dir) {
                Err(why) => InstalledPlugin {
                    name: id.clone(),
                    id,
                    version: None,
                    description: None,
                    enabled: false,
                    problem: Some(PluginProblem::Broken(why)),
                    replaces: Vec::new(),
                    fields: Vec::new(),
                },
                Ok(manifest) => {
                    let problem = if manifest.id == id {
                        read_overlay(&dir, &manifest).err()
                    } else {
                        Some(PluginProblem::Broken(format!(
                            "文件夹应以插件标识「{}」命名。",
                            manifest.id
                        )))
                    };
                    InstalledPlugin {
                        enabled: problem.is_none() && settings.enabled_plugins.contains(&id),
                        id,
                        replaces: overlay::replaced(&manifest),
                        name: manifest.name,
                        version: Some(manifest.version),
                        description: manifest.description,
                        problem,
                        fields: manifest.settings_schema,
                    }
                }
            })
            .collect();
        PluginInventory {
            plugins_dir: self.plugins_dir().display().to_string(),
            plugins,
            // Asked of what the hints load it with: one listed here can be drawn.
            ui_packs: UiPackLoader::new(&self.config_dir)
                .and_then(|packs| packs.list())
                .inspect_err(|err| tracing::warn!("UI packs not read: {err}"))
                .unwrap_or_default()
                .into_iter()
                .map(|pack| UiPack {
                    id: pack.id,
                    name: pack.name,
                })
                .collect(),
        }
    }

    /// The enabled plugins that can run.
    fn running(&self, settings: &PluginSettings) -> Vec<Plugin> {
        if settings.enabled_plugins.is_empty() {
            return Vec::new();
        }
        self.installed()
            .into_iter()
            .filter(|(id, _)| settings.enabled_plugins.contains(id))
            .filter_map(|(id, dir)| {
                let manifest = read_manifest(&dir).ok().filter(|m| m.id == id)?;
                let overlay = read_overlay(&dir, &manifest).ok()?;
                Some(Plugin { manifest, overlay })
            })
            .collect()
    }

    /// The built-in hints left to show while the overlays of the running plugins
    /// are up: `base` without what they draw instead.
    #[must_use]
    pub fn effective_native_hud_config(
        &self,
        base: &InputFeedbackConfig,
        settings: &PluginSettings,
    ) -> InputFeedbackConfig {
        let running = self.running(settings);
        let replaced: Vec<String> = running
            .iter()
            .flat_map(|plugin| overlay::replaced(&plugin.manifest))
            .collect();
        effective_native_feedback(base, replaced.iter().map(String::as_str))
    }

    /// Where the overlays of the running plugins go.
    #[must_use]
    pub fn overlays(&self, settings: &PluginSettings) -> Vec<PluginOverlaySpec> {
        self.running(settings)
            .into_iter()
            .map(|plugin| PluginOverlaySpec {
                placement: plugin.manifest.default_placement.unwrap_or_default(),
                plugin_id: plugin.manifest.id,
            })
            .collect()
    }

    /// What the overlays of the running plugins show, by plugin.
    #[must_use]
    pub fn overlay_contents(
        &self,
        settings: &PluginSettings,
        feedback: &InputFeedbackConfig,
    ) -> BTreeMap<String, PluginOverlay> {
        self.running(settings)
            .into_iter()
            .filter_map(|Plugin { manifest, overlay }| {
                let saved = settings.plugin_configs.get(&manifest.id);
                match overlay.look(&manifest.settings_schema, saved, feedback) {
                    Ok(look) => Some((
                        manifest.id.clone(),
                        PluginOverlay {
                            look,
                            topics: overlay::drawn_topics(&manifest),
                            draws: overlay::replaced(&manifest),
                        },
                    )),
                    Err(err) => {
                        tracing::warn!(plugin = manifest.id, "the overlay cannot be shown: {err}");
                        None
                    }
                }
            })
            .collect()
    }

    /// Mounts the overlays of the running plugins and removes all others.
    ///
    /// # Errors
    /// No UI is connected, or a window could not be made.
    pub fn sync_overlay_windows(&self, app: &DesktopApp, settings: &PluginSettings) -> Result<(), String> {
        app.windows()?.set_plugin_overlays(self.overlays(settings))
    }

    /// Installs a package, a folder or a `.zip` / `.cua-plugin` archive, over the
    /// version of it that is there. If it fails, that version stays.
    ///
    /// # Errors
    /// It is not a package, has a plugin this version cannot run, or the files
    /// could not be written.
    pub fn install_from_path(&self, source: &Path) -> Result<Installation, String> {
        let (unpacked, manifest) = self.unpack(source)?;
        let place = self.plugins_dir().join(&manifest.id);
        let replaced = read_manifest(&place).ok().map(|m| m.version);
        let failed = |err: io::Error| format!("无法写入插件目录：{err}");
        let old = tempfile::Builder::new()
            .prefix(".old-")
            .tempdir_in(self.plugins_dir())
            .map_err(failed)?;
        let old_version = old.path().join("plugin");
        let replacing = place.exists();
        if replacing {
            fs::rename(&place, &old_version).map_err(|err| format!("无法替换已安装的版本：{err}"))?;
        }
        if let Err(err) = fs::rename(unpacked.path(), &place) {
            if replacing && let Err(lost) = fs::rename(&old_version, &place) {
                let kept = old.keep();
                return Err(format!(
                    "{}；原版本未能放回（{lost}），保留在 {}",
                    failed(err),
                    kept.display()
                ));
            }
            return Err(failed(err));
        }
        Ok(Installation { manifest, replaced })
    }

    /// Copies the package at `source` next to the installed plugins.
    fn unpack(&self, source: &Path) -> Result<(TempDir, PluginManifest), String> {
        // Windows copies a path in quotes.
        let source = source.to_string_lossy();
        let source = Path::new(source.trim().trim_matches('"'));
        let kind = source.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase());
        let archive = matches!(kind.as_deref(), Some("zip" | "cua-plugin"));
        let meta = fs::metadata(source).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => "没有找到这个路径，请检查后重试。".to_owned(),
            _ => format!("无法读取这个路径：{err}"),
        })?;
        if !meta.is_dir() && !archive {
            return Err("请选择插件目录、.zip 或 .cua-plugin 文件。".to_owned());
        }
        let failed = |err: io::Error| format!("无法写入插件目录：{err}");
        fs::create_dir_all(self.plugins_dir()).map_err(failed)?;
        let staging = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(self.plugins_dir())
            .map_err(failed)?;
        let mut room = MAX_PLUGIN_BYTES;
        if meta.is_dir() {
            // Before copying what may be any folder.
            read_manifest(source)?;
            copy_dir(source, staging.path(), &mut room)?;
        } else {
            extract_zip(source, staging.path(), &mut room)?;
        }
        let manifest = read_manifest(staging.path())?;
        read_overlay(staging.path(), &manifest).map_err(|problem| problem.to_string())?;
        Ok((staging, manifest))
    }

    /// Deletes a plugin's files. One that is not there is no error.
    ///
    /// # Errors
    /// `plugin_id` is not a folder's name, or the files could not be deleted.
    pub fn uninstall(&self, plugin_id: &str) -> Result<(), String> {
        if plugin_id.is_empty() || plugin_id.starts_with('.') || plugin_id.contains(['/', '\\', ':']) {
            return Err("插件标识无效。".to_owned());
        }
        match fs::remove_dir_all(self.plugins_dir().join(plugin_id)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(format!("无法删除插件文件：{err}")),
            _ => Ok(()),
        }
    }
}

/// What the overlays of the running plugins show, by plugin.
///
/// # Errors
/// Reading them was interrupted.
pub async fn running_overlays(app: &DesktopApp) -> Result<BTreeMap<String, PluginOverlay>, String> {
    let config_dir = app.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let ui = load_config_from_dir(&config_dir).0.ui;
        PluginHost::new(config_dir).overlay_contents(&ui.plugins, &ui.feedback)
    })
    .await
    .map_err(|err| format!("读取插件悬浮层时出错：{err}"))
}

/// Reads a file of at most `limit` bytes that is no link.
fn read_file(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let failed = |err: io::Error| match err.kind() {
        io::ErrorKind::NotFound => format!("缺少 {name}。"),
        _ => format!("无法读取 {name}：{err}"),
    };
    if !fs::symlink_metadata(path).map_err(failed)?.is_file() {
        return Err(format!("{name} 不是普通文件。"));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(failed)?;
    if bytes.len() as u64 > limit {
        return Err(format!("{name} 超过 {} KiB。", limit / 1024));
    }
    Ok(bytes)
}

fn read_manifest(dir: &Path) -> Result<PluginManifest, String> {
    let bytes = read_file(&dir.join(MANIFEST), MAX_MANIFEST_BYTES)?;
    let manifest: PluginManifest = serde_json::from_slice(&bytes).map_err(|err| format!("{MANIFEST} 无效：{err}"))?;
    manifest.validate().map_err(|err| format!("{MANIFEST} 无效：{err}"))?;
    Ok(manifest)
}

/// The overlay of the plugin in `dir`, or why it cannot run.
fn read_overlay(dir: &Path, manifest: &PluginManifest) -> Result<Description, PluginProblem> {
    if let Some((what, why)) = overlay::unsupported(manifest) {
        return Err(PluginProblem::Unsupported { what, why });
    }
    if let Some(place) = &manifest.default_placement
        && !((40..=4096).contains(&place.width) && (24..=4096).contains(&place.height))
    {
        return Err(PluginProblem::Broken("悬浮层的尺寸无效。".to_owned()));
    }
    read_file(
        &dir.join(&manifest.entry[&PluginSlot::RuntimeOverlay]),
        MAX_MANIFEST_BYTES,
    )
    .and_then(|bytes| Description::parse(&bytes, &manifest.settings_schema))
    .map_err(PluginProblem::Broken)
}

const TOO_LARGE: &str = "插件超过 32 MiB。";

/// Copies at most `room` bytes, taking off what it copied.
fn copy_file(from: impl Read, to: &Path, room: &mut u64) -> Result<(), String> {
    let failed = |err: io::Error| format!("无法复制插件文件：{err}");
    let mut file = File::create(to).map_err(failed)?;
    let written = io::copy(&mut from.take(*room + 1), &mut file).map_err(failed)?;
    *room = room.checked_sub(written).ok_or(TOO_LARGE)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path, room: &mut u64) -> Result<(), String> {
    let failed = |err: io::Error| format!("无法复制插件文件：{err}");
    fs::create_dir_all(to).map_err(failed)?;
    for entry in fs::read_dir(from).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let kind = entry.file_type().map_err(failed)?;
        let to = to.join(entry.file_name());
        if kind.is_symlink() {
            return Err("插件不能包含符号链接。".to_owned());
        } else if kind.is_dir() {
            copy_dir(&entry.path(), &to, room)?;
        } else if kind.is_file() {
            copy_file(File::open(entry.path()).map_err(failed)?, &to, room)?;
        }
    }
    Ok(())
}

fn extract_zip(archive: &Path, to: &Path, room: &mut u64) -> Result<(), String> {
    let bad = |err: zip::result::ZipError| format!("无法读取压缩包：{err}");
    let failed = |err: io::Error| format!("无法解压插件文件：{err}");
    let mut archive = zip::ZipArchive::new(File::open(archive).map_err(failed)?).map_err(bad)?;
    for at in 0..archive.len() {
        let entry = archive.by_index(at).map_err(bad)?;
        // `None` for a path that leaves the folder it is extracted to.
        let path = entry.enclosed_name().ok_or("压缩包里有指向外部的路径。")?;
        let to = to.join(path);
        if entry.is_dir() {
            fs::create_dir_all(&to).map_err(failed)?;
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        copy_file(entry, &to, room)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
