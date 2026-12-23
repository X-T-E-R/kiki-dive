//! The app's own controls. `nsh_base` gives behavior and no look; everything
//! the pages place comes from here.

mod arrows;
mod button;
mod field;
mod icon;
mod leaving;
mod number;
mod range;
mod row;
mod secret;
mod shortcut;
mod select;
mod toggle;

pub use arrows::on_arrows;
pub use button::{Badge, Button, ButtonTone, IconButton, Tone, badge, button, hint, icon_button};
pub use field::{TextField, text_field};
pub use icon::{Icon, icon};
pub use leaving::on_leaving;
pub use number::{NumberField, NumberFieldElement, number_field};
pub use range::{EffortSlider, Range, effort_slider, range};
pub use row::{
    CollapsibleSection, Notice, SettingRow, SettingRowElement, SettingsGroup, cell,
    collapsible_section, notice, setting_row, settings_group,
};
pub use secret::{SecretField, secret_field};
pub use select::{Choice, Segmented, Select, segmented, select};
pub use shortcut::{ShortcutField, shortcut_field};
pub use toggle::{Checkbox, Toggle, checkbox, toggle};
