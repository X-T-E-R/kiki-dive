//! Whether the pointer is in what is sent of the screen, and how much of a window's
//! structure is told.

use divekit_contract::settings::{A11Y_MAX_DEPTH_CAP, A11Y_MAX_NODES_CAP, A11yPatch, EffectiveA11yConfig};
use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::commands::SettingsEngine;
use nsh_core::prelude::*;

use super::used::used;
use crate::{
    setting,
    settings::bound::toggle_row,
    store::Store,
    ui::{NumberFieldElement, collapsible_section, number_field, setting_row},
};

/// The shortest and longest a window's structure may take to read.
const TIMEOUT_MS: (f64, f64) = (100.0, 15_000.0);

pub fn capture(store: Store) -> impl IntoElement {
    collapsible_section()
        .id("display-capture")
        .title("系统光标与界面结构读取")
        .summary(store.setting(|c| {
            let pointer = if c.skydive.capture.include_cursor {
                "画面含光标"
            } else {
                "画面不含光标"
            };
            let told = effective(c);
            Some(SharedString::from(format!(
                "{pointer} · 结构最多 {} 层、{} 个节点",
                told.max_depth, told.max_nodes
            )))
        }))
        .child(toggle_row(
            "display-capture-cursor",
            "采集画面包含系统光标",
            setting!(skydive.capture.include_cursor),
        ))
        .child(structure(store))
}

fn effective(c: &AppConfig) -> EffectiveA11yConfig {
    c.config_resolver()
        .resolve_a11y(Some("byok"), None)
        .unwrap_or_default()
}

fn structure(store: Store) -> impl IntoElement {
    const ID: &str = "display-structure";
    let field = |label: &'static str,
                 get: fn(&EffectiveA11yConfig) -> f64,
                 set: fn(&mut A11yPatch, f64),
                 dress: fn(NumberFieldElement) -> NumberFieldElement| {
        dress(number_field().label(label))
            .value(store.setting(move |c| get(&effective(c))))
            .on_change(move |value: &f64| {
                let value = *value;
                store.set(ID, move |c| set(&mut c.a11y, value));
            })
    };
    let skydive = used(store, "a11y", SettingsEngine::Skydive);
    setting_row()
        .id(ID)
        .title("界面结构读取深度与超时")
        .badge(skydive.badge("SkyDive "))
        .note(move || skydive.reason())
        .stacked(true)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(field(
                    "读取层数",
                    |a| f64::from(a.max_depth),
                    |a, depth| a.max_depth = Some(depth as u32),
                    |f| f.unit("层").min(1.0).max(f64::from(A11Y_MAX_DEPTH_CAP)),
                ))
                .child(field(
                    "读取节点数",
                    |a| f64::from(a.max_nodes),
                    |a, nodes| a.max_nodes = Some(nodes as u32),
                    |f| f.unit("节点").min(1.0).max(f64::from(A11Y_MAX_NODES_CAP)),
                ))
                .child(field(
                    "读取超时",
                    |a| a.timeout_ms as f64,
                    |a, ms| a.timeout_ms = Some(ms as u64),
                    |f| f.unit("ms").min(TIMEOUT_MS.0).max(TIMEOUT_MS.1).step(100.0),
                )),
        )
}
