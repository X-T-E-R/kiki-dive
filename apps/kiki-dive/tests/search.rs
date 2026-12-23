//! A setting is found by the title it is shown under. The titles are read off the
//! page, so a row added or renamed without its words in the search fails here.

mod service;
mod support;

use std::{collections::BTreeSet, time::Duration};

use kiki_desktop_core::{DesktopEvent, commands::ControlHealth};
use kiki_dive::nav::{Page, search};
use service::Service;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(10);

/// The titles of the rows and of the folded parts on screen, told by their type.
fn titles(on: &Running) -> BTreeSet<String> {
    on.ui
        .screen()
        .layout_nodes()
        .into_iter()
        .filter_map(|node| node.text)
        .filter(|text| {
            text.text
                .spans
                .first()
                .is_some_and(|run| run.style.font_size.0 == 13.5 && run.style.font_weight == 500)
        })
        .map(|text| text.text.text.clone())
        // The screens this computer has are not settings.
        .filter(|title| !title.starts_with("显示器 "))
        .collect()
}

/// Looks up everything `page` shows with `config`, as a user types it. `rows` are
/// some that must be among them; `also` are words that lead to the page but are not
/// the name of a row of its own.
fn found_by_their_titles(page: Page, config: &str, rows: &[&str], also: &[&str]) -> Result<(), String> {
    looked_up(settings_at(page, config), page, rows, also)
}

fn looked_up(mut on: Running, page: Page, rows: &[&str], also: &[&str]) -> Result<(), String> {
    let mut parts = BTreeSet::new();
    for title in titles(&on) {
        let state = on.ui.screen().accessibility_state(&format!("role:button[{title}]"));
        if state.is_ok_and(|state| state.expanded == Some(false)) {
            on.ui.press(&format!("role:button[{title}]"))?;
            parts.insert(title);
        }
    }
    let mut titles = titles(&on);
    for row in rows {
        assert!(titles.contains(*row), "{row} is not among {titles:?}");
    }
    titles.extend(also.iter().map(|words| (*words).to_owned()));

    let lost: Vec<_> = titles
        .iter()
        .filter(|title| !search(title).iter().any(|entry| entry.page == page))
        .collect();
    assert!(lost.is_empty(), "not found on {}: {lost:?}", page.label());
    let own = |title: &str| {
        search(title)
            .into_iter()
            .find(|entry| entry.page == page && entry.label == title)
    };
    let unnamed: Vec<_> = titles
        .iter()
        .filter(|title| !parts.contains(*title) && !also.contains(&title.as_str()))
        .filter(|title| own(title).is_none())
        .collect();
    assert!(
        unnamed.is_empty(),
        "rows of {} that are not led to: {unnamed:?}",
        page.label()
    );

    // From another page: what was unfolded is folded again.
    let elsewhere = if page == Page::Appearance {
        Page::Plugins.label()
    } else {
        Page::Appearance.label()
    };
    for title in &titles {
        on.ui.press(&format!("role:button[{elsewhere}]"))?;
        on.ui.wait_for(&format!("role:header[{elsewhere}]"))?;
        on.ui.type_text("label:搜索设置", title)?;
        let entries = search(title);
        let row = own(title).filter(|_| !parts.contains(title));
        let entry = row.unwrap_or_else(|| entries.iter().find(|entry| entry.page == page).unwrap());
        // Other pages may have one of the same name.
        let nth = entries
            .iter()
            .take_while(|other| !std::ptr::eq(**other, entry))
            .filter(|other| other.label == entry.label)
            .count();
        on.ui.press(&format!("role:option[{}] >> nth={nth}", entry.label))?;
        on.ui.wait_for(&format!("role:header[{}]", page.label()))?;
        on.ui
            .wait_until(title, SOON, |screen| {
                screen.shows(title) || screen.matches(&format!("label:{title}")) == Ok(true)
            })
            .map_err(|why| format!("「{}」 does not lead to 「{title}」: {why}", entry.label))?;
        if row.is_some() {
            let there = ["text", "label"].map(|by| format!("id:{} >> {by}:{title}", entry.field));
            let screen = on.ui.screen();
            assert!(there.iter().any(|at| screen.matches(at) == Ok(true)), "not at {there:?}");
        }
    }
    Ok(())
}

#[test]
fn what_the_skydive_page_shows() -> Result<(), String> {
    found_by_their_titles(
        Page::SkyDive,
        "[skydive]\naccess_method = \"relay\"\ncursor_speed = \"custom\"\n",
        &["接入方式", "自定义移动速度", "工具结果上限"],
        &["中转地址", "中转密钥"],
    )
}

#[test]
fn what_the_display_page_shows() -> Result<(), String> {
    found_by_their_titles(
        Page::Display,
        "[skydive.display]\nscope = \"window\"\nbound_window_id = \"closed\"\n",
        &["绑定目标窗口", "帧率", "JPEG 质量", "界面结构读取深度与超时"],
        &["本机显示器与共享范围", "画面预算", "读取层数", "读取节点数", "读取超时"],
    )?;
    found_by_their_titles(
        Page::Display,
        "[skydive.display]\nscope = \"app\"\napp_id = \"closed\"\n\n[media]\nformat = \"png\"\n",
        &["选择专注应用", "PNG 压缩级别"],
        &[],
    )
}

#[test]
fn what_the_chat_page_shows() -> Result<(), String> {
    found_by_their_titles(Page::Chat, "", &["系统提示词"], &["语音识别"])
}

#[test]
fn what_the_voice_page_shows() -> Result<(), String> {
    // The models on offer, on the tab left out, have a search of their own.
    for (tab, row) in [
        ("播报", "如何收到回复"),
        ("输入与唤醒", "麦克风输入方式"),
        ("视觉识别", "图像清晰度与尺寸"),
    ] {
        let mut on = settings_at(Page::Voice, "");
        on.ui.press(&format!("role:tab[{tab}]"))?;
        looked_up(on, Page::Voice, &[row], &[]).map_err(|why| format!("{tab}: {why}"))?;
    }
    Ok(())
}

#[test]
fn what_the_execution_page_shows() -> Result<(), String> {
    found_by_their_titles(Page::Execution, "", &["我移动鼠标时暂停"], &[])
}

#[test]
fn what_the_appearance_page_shows() -> Result<(), String> {
    found_by_their_titles(
        Page::Appearance,
        "",
        &["减弱动效", "试看操作提示", "收起形态", "水平停靠位置"],
        &[],
    )
}

#[test]
fn what_the_devices_page_shows() -> Result<(), String> {
    found_by_their_titles(Page::Devices, "", &["脚本超时", "工作目录", "隔离桌面"], &["Ego 浏览器"])
}

#[test]
fn what_the_diagnostics_page_shows() -> Result<(), String> {
    let mut on = settings_at(Page::Diagnostics, "");
    let service = Service::start(&on.app);
    on.ui.press("重新探测")?;
    on.app.emit(DesktopEvent::ControlHealth(Some(ControlHealth::default())));
    on.ui.wait_for("快捷键与急停")?;
    let rows = ["本机控制服务", "快捷键与急停", "语音监听", "屏幕提示"];
    looked_up(on, Page::Diagnostics, &rows, &["预览、复制或导出"])?;
    drop(service);
    Ok(())
}

#[test]
fn what_the_plugins_page_shows() -> Result<(), String> {
    let on = settings_at(Page::Appearance, "");
    let pack = on.app.config_dir.join("ui-packs/aurora");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(
        pack.join("manifest.json"),
        r##"{"schemaVersion":1,"id":"aurora","name":"极光","version":"1","accentHex":"#22c55e"}"##,
    )
    .unwrap();
    let mut on = on;
    on.ui.press("role:button[插件]")?;
    on.ui.wait_for("外观包")?;
    looked_up(on, Page::Plugins, &["安装本地插件", "外观包"], &[])
}

#[test]
fn the_arrows_choose_among_what_it_finds() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    let typed = "快捷键";
    let found = search(typed);
    let second = found[1];
    assert_ne!(found[0].page, second.page, "or the arrow would not matter");
    on.ui.type_text("label:搜索设置", typed)?;
    on.ui.press_key("down")?;
    on.ui.submit("label:搜索设置")?;
    on.ui.wait_for(&format!("role:header[{}]", second.page.label()))
}
