//! Wire-compatible `BentoLayoutSpec` v1 schema (`zenterm` parity, fail-closed serde).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use super::freeform::FreeformNode;
use super::preset::{
    Column, PresetMapping, normalize_collapsed_slots, transition_bento_spec, weighted_partition,
};
use super::{
    BENTO_SCHEMA_VERSION, BentoError, MAX_BENTO_SPEC_BYTES, MAX_COLLAPSED_SLOTS, MAX_SLOT_BINDINGS,
    PageViewMode, PresetKind,
};

pub const PRESET_RATIO_MIN: u16 = 5;
pub const PRESET_RATIO_MAX: u16 = 90;
pub const PRESET_RATIO_TOTAL: u16 = 100;

/// Canonical v1 wire slot IDs for each preset (`zenterm-layout` parity).
pub const fn preset_slots(kind: PresetKind) -> &'static [&'static str] {
    match kind {
        PresetKind::Project => &[
            "project_conversation",
            "resources",
            "arch",
            "gantt",
            "execution",
            "browser",
            "terminal",
        ],
        PresetKind::Goal => &[
            "goal_conversation",
            "resources",
            "project_conversation",
            "arch",
            "gantt",
            "execution",
            "event_timeline",
            "browser",
            "terminal",
        ],
        PresetKind::Learn => &[
            "learn_conversation",
            "learn_resources",
            "learn_queue",
            "learn_mapping",
            "evidence",
            "browser",
            "terminal",
        ],
        PresetKind::Review => &[
            "review_conversation",
            "checks",
            "approval_queue",
            "diff",
            "terminal",
            "browser",
        ],
        PresetKind::Session => &[
            "session_list",
            "session_conversation",
            "replay_controls",
            "event_timeline",
            "gantt",
            "browser",
            "terminal",
        ],
    }
}

/// Left/center/right column weights/ratios shared by v1 specs and responsive presets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetRatios {
    pub left: u16,
    pub center: u16,
    pub right: u16,
}
pub type ColumnRatios = PresetRatios;

impl Default for PresetRatios {
    fn default() -> Self {
        Self::new(30, 45, 25)
    }
}

impl PresetRatios {
    pub const TOTAL: u16 = PRESET_RATIO_TOTAL;
    pub const MIN: u16 = PRESET_RATIO_MIN;
    pub const MAX: u16 = PRESET_RATIO_MAX;
    pub const STEP: i16 = 5;

    pub const fn new(left: u16, center: u16, right: u16) -> Self {
        Self {
            left,
            center,
            right,
        }
    }
    pub const fn to_preset_ratios(self) -> Self {
        self
    }
    pub const fn from_preset_ratios(ratios: Self) -> Self {
        ratios
    }
    pub const fn get(self, column: Column) -> u16 {
        match column {
            Column::Left => self.left,
            Column::Center => self.center,
            Column::Right => self.right,
        }
    }
    pub fn set(&mut self, column: Column, value: u16) {
        match column {
            Column::Left => self.left = value,
            Column::Center => self.center = value,
            Column::Right => self.right = value,
        }
    }

    pub fn validate(self) -> Result<(), BentoError> {
        let sum = self
            .left
            .saturating_add(self.center)
            .saturating_add(self.right);
        let ok = [self.left, self.center, self.right]
            .into_iter()
            .all(|v| (Self::MIN..=Self::MAX).contains(&v));
        if ok && sum == Self::TOTAL {
            return Ok(());
        }
        let (left, center, right) = (self.left, self.center, self.right);
        Err(BentoError::InvalidPresetRatios {
            left,
            center,
            right,
        })
    }

    pub fn bounded(self) -> Self {
        let w = [self.left.max(1), self.center.max(1), self.right.max(1)];
        let mut v = weighted_partition(u32::from(Self::TOTAL), &w);
        v.iter_mut()
            .for_each(|x| *x = (*x).clamp(Self::MIN, Self::MAX));
        let mut sum: i32 = v.iter().map(|&x| i32::from(x)).sum();
        let target = i32::from(Self::TOTAL);
        while sum != target {
            let (step, limit) = if sum < target {
                (1, Self::MAX)
            } else {
                (-1, Self::MIN)
            };
            let Some(i) = v.iter().position(|&x| x != limit) else {
                break;
            };
            v[i] = (i32::from(v[i]) + step) as u16;
            sum += step;
        }
        Self::new(v[0], v[1], v[2])
    }

    pub fn adjust_column(self, column: Column, delta: i16) -> Self {
        if delta == 0 {
            return self;
        }
        let mut vals = self.bounded();
        let old = vals.get(column);
        let req = (i32::from(old) + i32::from(delta))
            .clamp(i32::from(Self::MIN), i32::from(Self::MAX))
            - i32::from(old);
        if req == 0 {
            return vals;
        }
        let donors = match column {
            Column::Left => [Column::Center, Column::Right],
            Column::Center => [Column::Left, Column::Right],
            Column::Right => [Column::Center, Column::Left],
        };
        let (limit, sign) = if req > 0 {
            (Self::MIN, -1i32)
        } else {
            (Self::MAX, 1i32)
        };
        let mag = req.unsigned_abs().min(u32::from(u16::MAX)) as u16;
        let mut rem = mag;
        for d in donors {
            let cur = vals.get(d);
            let xfer = cur.abs_diff(limit).min(rem);
            vals.set(d, (i32::from(cur) + sign * i32::from(xfer)) as u16);
            rem -= xfer;
            if rem == 0 {
                break;
            }
        }
        let applied = (i32::from(old) - sign * i32::from(mag - rem)) as u16;
        vals.set(column, applied);
        vals
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowWeights {
    #[serde(default = "default_gantt_weight")]
    pub gantt: u16,
    #[serde(default = "default_execution_weight")]
    pub execution: u16,
}
const fn default_gantt_weight() -> u16 {
    70
}
const fn default_execution_weight() -> u16 {
    30
}
impl Default for RowWeights {
    fn default() -> Self {
        Self {
            gantt: 70,
            execution: 30,
        }
    }
}
impl RowWeights {
    pub fn validate(self) -> Result<(), BentoError> {
        if (1..=1000).contains(&self.gantt) && (1..=1000).contains(&self.execution) {
            return Ok(());
        }
        Err(BentoError::InvalidRowWeights {
            gantt: self.gantt,
            execution: self.execution,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetLayoutSpec {
    pub kind: PresetKind,
    #[serde(default)]
    pub ratios: PresetRatios,
    #[serde(default)]
    pub row_weights: RowWeights,
    #[serde(default)]
    pub collapsed: Vec<String>,
    #[serde(default)]
    pub slot_bindings: BTreeMap<String, String>,
}

impl PresetLayoutSpec {
    pub fn new(kind: PresetKind) -> Self {
        Self {
            kind,
            ratios: PresetRatios::default(),
            row_weights: RowWeights::default(),
            collapsed: Vec::new(),
            slot_bindings: BTreeMap::new(),
        }
    }
    pub fn normalize_collapsed(&mut self) {
        normalize_collapsed_slots(self.kind, &mut self.collapsed);
    }

    pub fn validate(&self) -> Result<(), BentoError> {
        self.ratios.validate()?;
        self.row_weights.validate()?;
        if self.collapsed.len() > MAX_COLLAPSED_SLOTS {
            return Err(BentoError::Invalid(format!(
                "collapsed slots exceed {MAX_COLLAPSED_SLOTS}"
            )));
        }
        if self.slot_bindings.len() > MAX_SLOT_BINDINGS {
            return Err(BentoError::Invalid(format!(
                "slot bindings exceed {MAX_SLOT_BINDINGS}"
            )));
        }
        let valid: BTreeSet<&str> = preset_slots(self.kind).iter().copied().collect();
        let check = |name: &str| {
            if name.is_empty() {
                Err(BentoError::EmptySlotId)
            } else if !valid.contains(name) {
                Err(BentoError::UnknownSlot(name.to_owned()))
            } else {
                Ok(())
            }
        };
        let mut seen = BTreeSet::new();
        for name in &self.collapsed {
            check(name)?;
            if !seen.insert(name.as_str()) {
                return Err(BentoError::DuplicateSlot(name.clone()));
            }
        }
        for (slot, block) in &self.slot_bindings {
            if block.is_empty() {
                return Err(BentoError::EmptySlotId);
            }
            check(slot)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DashboardFilter {
    #[default]
    All,
    Running,
    Attention,
    Linked,
    Standalone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardLayoutSpec {
    #[serde(default)]
    pub filter: DashboardFilter,
    #[serde(default)]
    pub selected_agent: Option<String>,
    #[serde(default = "default_true")]
    pub headless_suspend_vt: bool,
}
const fn default_true() -> bool {
    true
}
impl Default for DashboardLayoutSpec {
    fn default() -> Self {
        Self {
            filter: DashboardFilter::All,
            selected_agent: None,
            headless_suspend_vt: true,
        }
    }
}
impl DashboardLayoutSpec {
    pub fn validate(&self) -> Result<(), BentoError> {
        if self.selected_agent.as_deref() == Some("") {
            Err(BentoError::EmptySlotId)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreeformLayoutSpec {
    #[serde(default)]
    pub root: Option<FreeformNode>,
    #[serde(default)]
    pub magnified: Option<String>,
}
impl FreeformLayoutSpec {
    pub fn validate(&self) -> Result<(), BentoError> {
        let slots = self
            .root
            .as_ref()
            .map_or(Ok(HashSet::new()), FreeformNode::validate_tree)?;
        if let Some(m) = &self.magnified {
            if m.is_empty() {
                return Err(BentoError::EmptySlotId);
            }
            if !slots.contains(m) {
                return Err(BentoError::UnknownSlot(m.clone()));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BentoLayoutSpec {
    pub schema_version: u32,
    pub mode: PageViewMode,
    #[serde(default)]
    pub preset: Option<PresetLayoutSpec>,
    #[serde(default)]
    pub freeform: Option<FreeformLayoutSpec>,
    #[serde(default)]
    pub dashboard: Option<DashboardLayoutSpec>,
}

impl BentoLayoutSpec {
    fn empty(mode: PageViewMode) -> Self {
        Self {
            schema_version: BENTO_SCHEMA_VERSION,
            mode,
            preset: None,
            freeform: None,
            dashboard: None,
        }
    }
    pub fn preset_default(kind: PresetKind) -> Self {
        let mut s = Self::empty(PageViewMode::Preset);
        s.preset = Some(PresetLayoutSpec::new(kind));
        s
    }
    pub fn freeform_default(ff: FreeformLayoutSpec) -> Self {
        let mut s = Self::empty(PageViewMode::Freeform);
        s.freeform = Some(ff);
        s
    }
    pub fn dashboard_default() -> Self {
        let mut s = Self::empty(PageViewMode::Dashboard);
        s.dashboard = Some(DashboardLayoutSpec::default());
        s
    }

    pub fn validate(&self) -> Result<(), BentoError> {
        if self.schema_version != BENTO_SCHEMA_VERSION {
            let (found, expected) = (self.schema_version, BENTO_SCHEMA_VERSION);
            return Err(BentoError::SchemaVersion { found, expected });
        }
        if let Some(p) = &self.preset {
            p.validate()?;
        }
        if let Some(f) = &self.freeform {
            f.validate()?;
        }
        if let Some(d) = &self.dashboard {
            d.validate()?;
        }
        Ok(())
    }

    fn check_size(found: usize) -> Result<(), BentoError> {
        if found > MAX_BENTO_SPEC_BYTES {
            return Err(BentoError::SpecTooLarge {
                found,
                max: MAX_BENTO_SPEC_BYTES,
            });
        }
        Ok(())
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, BentoError> {
        Self::check_size(bytes.len())?;
        let spec: Self =
            serde_json::from_slice(bytes).map_err(|e| BentoError::Json(e.to_string()))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn to_json_bytes(&self) -> Result<Vec<u8>, BentoError> {
        self.validate()?;
        let mut bytes =
            serde_json::to_vec_pretty(self).map_err(|e| BentoError::Json(e.to_string()))?;
        bytes.push(b'\n');
        Self::check_size(bytes.len())?;
        Ok(bytes)
    }

    pub fn switch_mode(
        &mut self,
        m: PageViewMode,
        k: Option<PresetKind>,
        s: &[&str],
    ) -> PresetMapping {
        transition_bento_spec(self, m, k, None, Some(s))
    }
}
