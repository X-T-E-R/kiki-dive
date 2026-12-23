//! Persisted user BentoBox layout preferences and pre-v1 migration.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::preset::{LayoutModel, LayoutPreset};
use super::spec::ColumnRatios;
use super::{PaneId, TabId};

pub const LAYOUT_SCHEMA_VERSION: u16 = 1;
pub const MAX_LAYOUT_PREFERENCES_BYTES: usize = 256 * 1024;
pub const MAX_LAYOUT_PROFILES: usize = 64;
pub const MAX_LAYOUT_COLLAPSED_PANES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedTabLayout {
    pub ratios: ColumnRatios,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub row_weights: BTreeMap<PaneId, u16>,
    #[serde(default)]
    pub collapsed: BTreeSet<PaneId>,
    #[serde(default)]
    pub focused: Option<PaneId>,
}
impl PersistedTabLayout {
    pub fn from_model(m: &LayoutModel) -> Self {
        Self {
            ratios: m.ratios,
            row_weights: m.row_weights.clone(),
            collapsed: m.collapsed.clone(),
            focused: m.focused,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileLayoutPreferences {
    #[serde(default)]
    pub tabs: BTreeMap<TabId, PersistedTabLayout>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutPreferences {
    pub schema_version: u16,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileLayoutPreferences>,
}
impl Default for LayoutPreferences {
    fn default() -> Self {
        Self {
            schema_version: LAYOUT_SCHEMA_VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    #[error("unsupported layout schema {found} (expected {expected})")]
    SchemaVersion { found: u16, expected: u16 },
    #[error("layout profile `{0}` is invalid")]
    InvalidProfile(String),
    #[error("layout preferences contain too many profiles (maximum {0})")]
    TooManyProfiles(usize),
    #[error("layout profile `{profile}` contains too many tabs (maximum {max})")]
    TooManyTabs { profile: String, max: usize },
    #[error("layout tab `{tab}` has out-of-range ratios")]
    InvalidRatios { tab: TabId },
    #[error("layout tab `{tab}` has too many collapsed panes (maximum {max})")]
    TooManyCollapsed { tab: TabId, max: usize },
    #[error("pane `{pane}` does not belong to tab `{tab}`")]
    UnknownPane { tab: TabId, pane: PaneId },
    #[error("layout JSON: {0}")]
    Json(String),
}

type Res<T = ()> = Result<T, LayoutError>;

fn json_err(e: impl ToString) -> LayoutError {
    LayoutError::Json(e.to_string())
}
fn check_len(len: usize) -> Res {
    if len > MAX_LAYOUT_PREFERENCES_BYTES {
        let msg = format!("layout preferences exceed {MAX_LAYOUT_PREFERENCES_BYTES} bytes");
        return Err(LayoutError::Json(msg));
    }
    Ok(())
}

impl LayoutPreferences {
    pub fn validate(&self) -> Res {
        if self.schema_version != LAYOUT_SCHEMA_VERSION {
            let (found, expected) = (self.schema_version, LAYOUT_SCHEMA_VERSION);
            return Err(LayoutError::SchemaVersion { found, expected });
        }
        if self.profiles.len() > MAX_LAYOUT_PROFILES {
            return Err(LayoutError::TooManyProfiles(MAX_LAYOUT_PROFILES));
        }
        for (profile, prefs) in &self.profiles {
            validate_profile_name(profile)?;
            if prefs.tabs.len() > TabId::ALL.len() {
                let (profile, max) = (profile.clone(), TabId::ALL.len());
                return Err(LayoutError::TooManyTabs { profile, max });
            }
            for (&tab, state) in &prefs.tabs {
                validate_tab_state(tab, state)?;
            }
        }
        Ok(())
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Res<Self> {
        Self::from_json_bytes_with_migration(bytes).map(|(p, _)| p)
    }

    pub fn from_json_bytes_with_migration(bytes: &[u8]) -> Res<(Self, bool)> {
        check_len(bytes.len())?;
        let val: serde_json::Value = serde_json::from_slice(bytes).map_err(json_err)?;
        let migrated = val.get("schema_version").is_none();
        let ver = val
            .get("schema_version")
            .and_then(serde_json::Value::as_u64);
        let schema = ver.map(|v| u16::try_from(v).unwrap_or(u16::MAX));
        let prefs = match schema {
            Some(found) if found != LAYOUT_SCHEMA_VERSION => {
                return Err(LayoutError::SchemaVersion {
                    found,
                    expected: LAYOUT_SCHEMA_VERSION,
                });
            }
            Some(_) => serde_json::from_value(val).map_err(json_err)?,
            None => {
                let legacy: LayoutModel = serde_json::from_value(val).map_err(json_err)?;
                let mut prefs = Self::default();
                prefs.set_model(None, &legacy)?;
                prefs
            }
        };
        prefs.validate()?;
        Ok((prefs, migrated))
    }

    pub fn to_json_bytes(&self) -> Res<Vec<u8>> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self).map_err(json_err)?;
        bytes.push(b'\n');
        check_len(bytes.len())?;
        Ok(bytes)
    }

    pub fn tab_state(&self, prof: Option<&str>, tab: TabId) -> Res<Option<&PersistedTabLayout>> {
        Ok(self
            .profiles
            .get(&profile_key(prof)?)
            .and_then(|e| e.tabs.get(&tab)))
    }

    pub fn model_for(&self, prof: Option<&str>, tab: TabId) -> Res<LayoutModel> {
        self.validate()?;
        let mut m = LayoutModel::new(tab);
        if let Some(s) = self.tab_state(prof, tab)? {
            (m.ratios, m.focused) = (s.ratios, s.focused);
            (m.row_weights, m.collapsed) = (s.row_weights.clone(), s.collapsed.clone());
        }
        Ok(m)
    }

    pub fn set_model(&mut self, prof: Option<&str>, model: &LayoutModel) -> Res<bool> {
        let (key, state) = (profile_key(prof)?, PersistedTabLayout::from_model(model));
        validate_tab_state(model.tab, &state)?;
        self.validate()?;
        let mut next = self.clone();
        let entry = next.profiles.entry(key).or_default();
        if entry.tabs.get(&model.tab) == Some(&state) {
            return Ok(false);
        }
        entry.tabs.insert(model.tab, state);
        next.validate()?;
        *self = next;
        Ok(true)
    }

    pub fn reset_tab(&mut self, prof: Option<&str>, tab: TabId) -> Res<bool> {
        let key = profile_key(prof)?;
        let Some(entry) = self.profiles.get_mut(&key) else {
            return Ok(false);
        };
        let changed = entry.tabs.remove(&tab).is_some();
        if entry.tabs.is_empty() {
            self.profiles.remove(&key);
        }
        Ok(changed)
    }
    pub fn reset_profile(&mut self, prof: Option<&str>) -> Res<bool> {
        Ok(self.profiles.remove(&profile_key(prof)?).is_some())
    }
}

pub(super) fn validate_tab_state(tab: TabId, state: &PersistedTabLayout) -> Res {
    state
        .ratios
        .validate()
        .map_err(|_| LayoutError::InvalidRatios { tab })?;
    if state.collapsed.len() > MAX_LAYOUT_COLLAPSED_PANES {
        return Err(LayoutError::TooManyCollapsed {
            tab,
            max: MAX_LAYOUT_COLLAPSED_PANES,
        });
    }
    let valid: BTreeSet<PaneId> = LayoutPreset::for_tab(tab)
        .panes
        .into_iter()
        .map(|p| p.id)
        .collect();
    for (&pane, &w) in &state.row_weights {
        if !valid.contains(&pane) {
            return Err(LayoutError::UnknownPane { tab, pane });
        }
        if !(1..=1000).contains(&w) {
            return Err(LayoutError::InvalidRatios { tab });
        }
    }
    for &pane in &state.collapsed {
        if !valid.contains(&pane) {
            return Err(LayoutError::UnknownPane { tab, pane });
        }
    }
    if let Some(pane) = state.focused
        && !valid.contains(&pane)
    {
        return Err(LayoutError::UnknownPane { tab, pane });
    }
    Ok(())
}

fn profile_key(profile: Option<&str>) -> Res<String> {
    let p = profile.unwrap_or("default");
    validate_profile_name(p)?;
    Ok(p.to_owned())
}
fn validate_profile_name(p: &str) -> Res {
    let ok = !p.is_empty()
        && p.len() <= 128
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    ok.then_some(())
        .ok_or_else(|| LayoutError::InvalidProfile(p.to_owned()))
}
