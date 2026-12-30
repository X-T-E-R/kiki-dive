//! 按模型分配权限: which engine may use which tool; and the local programs that
//! work along, as they are configured.

use kiki_dive_runtime::config::UplinkConfig;
use kiki_desktop_core::commands::{CapabilityLayer, ToolCapabilityReport};
use nsh_core::prelude::*;

use super::{Around, part};
use crate::{
    store::Store,
    theme,
    ui::{Tone, badge, collapsible_section, setting_row, settings_group, toggle},
};

const COLUMN: f32 = 76.0;

/// The engines, as the configuration names them and as people do.
const ENGINES: [(&str, &str); 2] = [("skydive", "SkyDive"), ("chat", "通用对话")];

/// What a permission is about.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Tool {
    /// Its name in the configuration.
    id: &'static str,
    /// The row's.
    row: &'static str,
    label: &'static str,
    /// Where it is listed until the backend says.
    layer: CapabilityLayer,
}

const fn tool(id: &'static str, row: &'static str, label: &'static str, layer: CapabilityLayer) -> Tool {
    Tool { id, row, label, layer }
}

const TOOLS: [Tool; 11] = {
    use CapabilityLayer::{Device, Software};
    [
        tool("desktop_input", "devices-allow-desktop", "本机电脑控制", Software),
        tool("window_list", "devices-allow-windows", "列举桌面窗口", Software),
        tool("ego_browser", "devices-allow-browser", "浏览器自动化（Ego）", Software),
        tool("mcp_external_tools", "devices-allow-mcp", "外部 MCP 工具服务器", Software),
        tool("send_user_message", "devices-allow-message", "向我发送消息", Software),
        tool("send_artifact", "devices-allow-artifact", "发送结果卡片", Software),
        tool("clipboard_read", "devices-allow-clipboard-read", "读取剪贴板", Software),
        tool("clipboard_write", "devices-allow-clipboard-write", "写入剪贴板", Software),
        tool("remote_desktop", "devices-allow-remote", "远程电脑", Device),
        tool("android_device", "devices-allow-phone", "手机设备控制", Device),
        tool("isolated_seat", "devices-allow-seat", "隔离桌面", Device),
    ]
};

pub fn permissions(around: Around) -> impl IntoElement {
    view()
        .gap(px(14.0))
        .child(part("按模型分配权限"))
        .child(tools(around, "本机软件", CapabilityLayer::Software))
        .child(tools(around, "连接设备后可用", CapabilityLayer::Device))
        .child(programs(around.store))
}

fn tools(around: Around, title: &'static str, layer: CapabilityLayer) -> impl IntoElement {
    let here = computed(move || {
        let of = |tool: &Tool| report(around, tool.id, |r| r.layer).unwrap_or(tool.layer);
        TOOLS.into_iter().filter(|tool| of(tool) == layer).collect::<Vec<_>>()
    });
    settings_group()
        .title(title)
        // Over the switches: a row's own padding and border are to their right.
        .action(
            view()
                .flex_row()
                .pr(px(15.0))
                .children(ENGINES.map(|(_, name)| {
                    column().child(
                        text(name)
                            .text_size(px(12.0))
                            .text_color(theme::INK_SECONDARY),
                    )
                })),
        )
        .child(each(
            here,
            |tool: &Tool| tool.id,
            move |tool, _| row(around, tool.get_untracked()),
        ))
}

fn column() -> View {
    view().w(px(COLUMN)).items_center()
}

/// What `read` finds in the last report on the tool `id`.
fn report<T>(around: Around, id: &str, read: impl FnOnce(&ToolCapabilityReport) -> T) -> Option<T> {
    around.tools.with(|all| all?.iter().find(|r| r.id == id).map(read))
}

fn row(around: Around, tool: Tool) -> impl IntoElement {
    setting_row()
        .id(tool.row)
        .title(tool.label)
        .note(move || {
            let reason = report(around, tool.id, |r| r.reason.clone()).flatten();
            reason.map(SharedString::from)
        })
        .child(view().flex_row().children(ENGINES.map(|(engine, name)| {
            column().child(permission(around, tool, engine, name))
        })))
}

fn permission(
    around: Around,
    Tool { id, row, label, .. }: Tool,
    engine: &'static str,
    name: &'static str,
) -> impl IntoElement {
    let store = around.store;
    let chosen = store.setting(move |c| c.tools.permissions.get(engine)?.get(id).copied());
    let supported = computed(move || report(around, id, |r| r.supported).unwrap_or(true));
    // The report is as old as the last look; a choice shows at once.
    let on = move || {
        let effective = || report(around, id, |r| r.allowed.get(engine).copied()).flatten();
        supported.get() && chosen.get().or_else(effective).unwrap_or(true)
    };
    toggle()
        .label(if engine == "skydive" {
            format!("允许 {name} 使用{label}")
        } else {
            format!("允许{name}使用{label}")
        })
        .on(on)
        .disabled(move || !supported.get())
        .on_change(move |on: &bool| {
            let on = *on;
            store.set(row, move |c| {
                c.tools
                    .permissions
                    .entry(engine.to_owned())
                    .or_default()
                    .insert(id.to_owned(), on);
            });
        })
}

fn programs(store: Store) -> impl IntoElement {
    let programs = store.setting(|c| {
        c.uplinks
            .iter()
            .map(|(id, program)| (id.clone(), program.clone()))
            .collect::<Vec<(String, UplinkConfig)>>()
    });
    when(
        move || programs.with(|p| !p.is_empty()),
        move || {
            collapsible_section()
                .id("devices-programs")
                .title("本地协作程序")
                .summary(move || Some(programs.with(|p| format!("已配置 {} 项", p.len())).into()))
                .child(each(
                    programs,
                    |(id, _)| id.clone(),
                    |program, _| {
                        let enabled = computed(move || program.with(|(_, p)| p.enabled));
                        setting_row()
                            .title(move || program.with(|(id, _)| SharedString::from(id.clone())))
                            .note(move || Some(program.with(|(_, p)| p.executable.clone()).into()))
                            .child(
                                badge()
                                    .label(move || if enabled.get() { "已启用" } else { "未启用" })
                                    .tone(move || {
                                        if enabled.get() { Tone::Ok } else { Tone::Neutral }
                                    }),
                            )
                    },
                ))
        },
    )
}
