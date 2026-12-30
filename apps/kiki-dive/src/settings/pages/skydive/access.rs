//! How SkyDive reaches its service, and what is known of that connection.

use kiki_dive_runtime::config::SkydiveAccessMethod;
use kiki_desktop_core::{commands::SettingsEngine, skydive_oauth::ServiceAccess};
use nsh_core::prelude::*;

use super::{
    login::{self, Login},
    relay,
    status::Checks,
};
use crate::{
    setting,
    settings::{
        bound::{name_of, segmented_row, value_named},
        pages::display::used::{Used, used},
    },
    store::Store,
    ui::{Choice, Tone, badge, select, setting_row, settings_group},
};

const MEDIA_MODES: [(&str, &str); 3] = [
    ("cpr_relay", "中继"),
    ("direct", "直连"),
    ("service_default", "跟随服务"),
];

/// What the page's parts share.
#[derive(Clone, Copy)]
pub struct Access {
    pub store: Store,
    /// Through a relay, rather than the account signed in here.
    pub relay: Memo<bool>,
    /// What the chosen way needs is here. Whether the service takes it is another
    /// matter.
    pub ready: Memo<bool>,
    /// Whether the service takes the account signed in here.
    pub service: Memo<ServiceAccess>,
    media_mode: Used,
    /// How media travels.
    media: Memo<SharedString>,
    pub login: Login,
    pub checks: Checks,
}

impl Access {
    pub fn new(store: Store) -> Self {
        let relay = store.setting(|c| c.skydive.access_method == SkydiveAccessMethod::Relay);
        let ready = computed(move || {
            let relay = relay.get();
            store.snapshot.with(|s| {
                let status = &s.skydive_status;
                if relay {
                    status.configured && !status.base_url.trim().is_empty()
                } else {
                    status.oauth_signed_in
                }
            })
        });
        let service = computed(move || {
            store
                .skydive_auth
                .with(|told| told.as_ref().and_then(|told| told.service.clone()))
                .or_else(|| store.snapshot.with(|s| s.skydive_status.oauth_service.clone()))
                .unwrap_or(ServiceAccess::Unverified)
        });
        let media_mode = used(store, "ui.skydive_gateway.media_mode", SettingsEngine::Skydive);
        let media = computed(move || {
            let instead = media_mode.never().then(|| media_mode.value()).flatten();
            match instead.as_ref().and_then(|mode| mode.as_str()) {
                Some(mode) => SharedString::from(mode.to_owned()),
                None => store
                    .snapshot
                    .with(|s| name_of(&s.config.ui.skydive_gateway.media_mode)),
            }
        });
        Self {
            store,
            relay,
            ready,
            service,
            media_mode,
            media,
            login: Login::new(store),
            checks: Checks::new(store),
        }
    }

    /// The media mode's name.
    pub fn media_label(self) -> &'static str {
        let mode = self.media.get();
        MEDIA_MODES
            .iter()
            .find(|(name, _)| *name == mode.as_str())
            .map_or("", |(_, label)| *label)
    }

    fn state(self) -> (Tone, &'static str) {
        match (self.ready.get(), self.relay.get()) {
            (true, true) => match self.checks.relay.with(|c| c.as_ref().map(|c| c.ok)) {
                Some(true) => (Tone::Ok, "已就绪"),
                Some(false) => (Tone::Warn, "检查未通过"),
                None => (Tone::Neutral, "已配置"),
            },
            (true, false) => match self.service.get() {
                ServiceAccess::Unverified => (Tone::Neutral, "等待核验"),
                ServiceAccess::Checking => (Tone::Neutral, "正在核验"),
                ServiceAccess::Verified => (Tone::Ok, "已核验"),
                ServiceAccess::Refused { .. } => (Tone::Warn, "服务不接受"),
                ServiceAccess::Failed { .. } => (Tone::Warn, "未能核验"),
            },
            (false, true) => (Tone::Neutral, "未配置"),
            (false, false) => {
                let ended = self
                    .store
                    .snapshot
                    .with(|s| s.skydive_status.oauth_account_display.is_some());
                if self.login.waiting() {
                    (Tone::Neutral, "等待授权")
                } else if ended {
                    (Tone::Warn, "需要重新登录")
                } else if self.login.failed() {
                    (Tone::Warn, "登录未完成")
                } else {
                    (Tone::Neutral, "未配置")
                }
            }
        }
    }
}

pub fn panel(access: Access) -> impl IntoElement {
    settings_group()
        .child(
            segmented_row(
                "skydive-access-method",
                "接入方式",
                setting!(skydive.access_method),
                &[("local_oauth", "本机账号登录"), ("relay", "中转服务")],
            )
            .badge(
                badge()
                    .tone(move || access.state().0)
                    .label(move || access.state().1),
            ),
        )
        .child(
            when(access.relay, move || relay::relay(access))
                .otherwise(move || login::login(access)),
        )
        .child(media(access))
}

fn media(access: Access) -> impl IntoElement {
    const ID: &str = "skydive-media-mode";
    let Access {
        store, media_mode, ..
    } = access;
    setting_row()
        .id(ID)
        .title("音画传输")
        .badge(media_mode.badge(""))
        .note(move || media_mode.reason())
        .child(
            select()
                .label("音画传输")
                .options(Choice::list(&MEDIA_MODES))
                .value(access.media)
                .disabled(move || media_mode.never())
                .on_change(move |mode: &SharedString| {
                    let mode = mode.clone();
                    store.change(ID, move |c| {
                        c.ui.skydive_gateway.media_mode = value_named(&mode)?;
                        Ok(())
                    });
                }),
        )
}
