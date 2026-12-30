//! What the service says when asked: whether it takes the connection, how much
//! of the plan is used, and what the account is linked to.

use std::time::Duration;

use kiki_dive_runtime::config::{SkydiveAccessMethod, SkydiveMediaMode};
use kiki_desktop_core::{
    commands::{
        self, DesktopConfigSnapshot, SkydivePrimaryDotReceipt, SkydiveUsageReceipt,
        SkydiveVerifyReceipt,
    },
    skydive_oauth::ServiceAccess,
};
use nsh_core::{
    prelude::*,
    time::{Instant, now},
};

use super::{access::Access, failure, line};
use crate::{
    settings::bound::name_of,
    store::Store,
    ui::{ButtonTone, button, cell, settings_group},
};

/// How often "n 分钟前" is brought up to date.
const TICK: Duration = Duration::from_secs(30);

/// What an answer is about.
#[derive(Clone, PartialEq)]
enum Connection {
    Account {
        signed_in: bool,
        name: Option<String>,
    },
    Relay {
        base: String,
        media: SharedString,
        key: Option<String>,
    },
}

impl Connection {
    fn now(s: &DesktopConfigSnapshot) -> Self {
        if s.config.skydive.access_method == SkydiveAccessMethod::Relay {
            return Self::relay(s);
        }
        Self::Account {
            signed_in: s.skydive_status.oauth_signed_in,
            name: s.skydive_status.oauth_account_ref.clone(),
        }
    }

    fn relay(s: &DesktopConfigSnapshot) -> Self {
        let gateway = &s.config.ui.skydive_gateway;
        Self::Relay {
            base: gateway.base_url.clone(),
            media: name_of(&gateway.media_mode),
            key: s.skydive_status.key_masked_last4.clone(),
        }
    }
}

/// What a check of a relay found.
#[derive(Clone, PartialEq)]
pub struct Checked {
    pub ok: bool,
    pub http_status: Option<u16>,
    /// How the service says media will travel.
    pub media: Option<String>,
    pub message: Option<String>,
    /// The service takes no choice of how media travels.
    pub follow_service: bool,
}

impl From<SkydiveVerifyReceipt> for Checked {
    fn from(receipt: SkydiveVerifyReceipt) -> Self {
        Self {
            ok: receipt.ok,
            http_status: receipt.http_status,
            media: receipt.echoed_media_mode,
            message: receipt.message,
            follow_service: receipt.suggest_service_default,
        }
    }
}

/// An answer, and when it came.
#[derive(Clone, PartialEq)]
struct Answer {
    at: Instant,
    words: Result<String, String>,
}

/// The answers of this visit to the page. A change of the connection drops those
/// about another one, and any still on their way.
#[derive(Clone, Copy)]
pub struct Checks {
    store: Store,
    /// The page: it outlives the buttons that ask.
    owner: Owner,
    round: Stored<u64>,
    now: Memo<Connection>,
    found: Signal<Option<(Connection, Checked)>>,
    /// What was found of the relay in use.
    pub relay: Memo<Option<Checked>>,
    usage: Signal<Option<Answer>>,
    link: Signal<Option<Answer>>,
    checking: Signal<bool>,
    reading_usage: Signal<bool>,
    reading_link: Signal<bool>,
}

impl Checks {
    pub fn new(store: Store) -> Self {
        let now = computed(move || store.snapshot.with(|s| Connection::now(s)));
        let found = signal(None::<(Connection, Checked)>);
        let relay = computed(move || {
            let now = now.get();
            found.with(|f| {
                let (about, checked) = f.as_ref()?;
                (*about == now).then(|| checked.clone())
            })
        });
        let checks = Self {
            store,
            owner: Owner::current(),
            round: stored(0),
            now,
            found,
            relay,
            usage: signal(None),
            link: signal(None),
            checking: signal(false),
            reading_usage: signal(false),
            reading_link: signal(false),
        };
        let first = stored(true);
        effect(move || {
            now.with(|_| ());
            if !first.replace(false) {
                untracked(|| checks.forget());
            }
        });
        checks
    }

    /// A relay was found good, and the settings were read again once it was saved.
    /// They may be shown before or after this.
    pub fn verified(self, receipt: SkydiveVerifyReceipt, saved: &DesktopConfigSnapshot) {
        self.found
            .set(Some((Connection::relay(saved), receipt.into())));
    }

    fn forget(self) {
        self.round.with(|r| *r += 1);
        batch(|| {
            if self.relay.with(Option::is_none) {
                self.found.set(None);
            }
            self.usage.set(None);
            self.link.set(None);
            self.checking.set(false);
            self.reading_usage.set(false);
            self.reading_link.set(false);
        });
    }

    /// Asks with `call`, unless already asking; `take` gets the answer if the
    /// connection is still the one asked about.
    fn ask<T: 'static>(
        self,
        busy: Signal<bool>,
        call: impl Future<Output = Result<T, String>> + 'static,
        take: impl FnOnce(Result<T, String>) + 'static,
    ) {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let round = self.round.get();
        self.owner.run(|| {
            spawn(async move {
                let answer = call.await;
                if self.round.get() == round {
                    batch(|| {
                        busy.set(false);
                        take(answer);
                    });
                }
            })
        });
    }

    fn check(self) {
        let about = self.now.get_untracked();
        let relay = matches!(about, Connection::Relay { .. });
        let method = if relay { "relay" } else { "local_oauth" };
        let call = self.store.call(move |app| async move {
            commands::check_skydive_connection(&app, method.to_owned(), None, None).await
        });
        self.ask(self.checking, call, move |answer| {
            let checked = match answer {
                // What the service makes of an account is told to every page.
                Ok(_) if !relay => return,
                Err(message) if !relay => return self.store.fail(message),
                Ok(receipt) => receipt.into(),
                Err(message) => Checked {
                    ok: false,
                    http_status: None,
                    media: None,
                    message: Some(message),
                    follow_service: false,
                },
            };
            self.found.set(Some((about, checked)));
        });
    }

    fn read_usage(self) {
        let call = self
            .store
            .call(|app| async move { commands::fetch_skydive_usage(&app).await });
        self.ask(self.reading_usage, call, move |answer| {
            self.usage.set(Some(Answer {
                at: now(),
                words: answer.map(|usage| used(&usage)),
            }));
        });
    }

    fn read_link(self) {
        let call = self
            .store
            .call(|app| async move { commands::fetch_skydive_primary_dot(&app).await });
        self.ask(self.reading_link, call, move |answer| {
            self.link.set(Some(Answer {
                at: now(),
                words: answer.map(|link: SkydivePrimaryDotReceipt| {
                    if link.available { "已关联" } else { "未关联" }.to_owned()
                }),
            }));
        });
    }
}

fn used(usage: &SkydiveUsageReceipt) -> String {
    let share = usage.secondary_used_percent.map_or_else(
        || "服务未返回额度窗口".to_owned(),
        |percent| format!("已用 {}%", (percent * 10.0).round() / 10.0),
    );
    if usage.rate_limit_reached {
        format!("{share} · 已达使用上限")
    } else {
        share
    }
}

fn ago(at: Instant) -> String {
    match now().saturating_duration_since(at).as_secs() / 60 {
        0 => "刚刚".to_owned(),
        minutes @ 1..60 => format!("{minutes} 分钟前"),
        minutes => format!("{} 小时前", minutes / 60),
    }
}

fn summary(access: Access) -> String {
    let mut parts = Vec::new();
    if !access.relay.get() {
        parts.push(
            match access.service.get() {
                ServiceAccess::Unverified => "等待核验服务权限",
                ServiceAccess::Checking => "正在核验服务权限",
                ServiceAccess::Verified => "已核验服务权限",
                ServiceAccess::Refused { .. } => "服务不接受这个账号",
                ServiceAccess::Failed { .. } => "未能核验服务权限",
            }
            .to_owned(),
        );
    }
    parts.push(format!("当前传输偏好：{}", access.media_label()));
    access.checks.relay.with(|checked| {
        let Some(checked) = checked else { return };
        if let Some(status) = checked.http_status {
            parts.push(format!("HTTP {status}"));
        }
        if let Some(media) = checked.media.as_deref().filter(|m| !m.is_empty()) {
            parts.push(format!("服务确认传输：{media}"));
        }
        if let Some(message) = checked.message.as_deref().filter(|m| checked.ok && !m.is_empty()) {
            parts.push(message.to_owned());
        }
    });
    parts.join(" · ")
}

/// Why the service does not take the connection, or why that is not known.
fn problem(access: Access) -> Option<String> {
    if access.relay.get() {
        return access
            .checks
            .relay
            .with(|c| c.as_ref().filter(|c| !c.ok)?.message.clone());
    }
    match access.service.get() {
        ServiceAccess::Refused { message } | ServiceAccess::Failed { message } => Some(message),
        _ => None,
    }
}

fn answer(title: &'static str, answer: Signal<Option<Answer>>, tick: Signal<u32>) -> impl IntoElement {
    dynamic(move || {
        let Some(Answer { at, words }) = answer.get() else {
            return view().hidden().into_element();
        };
        match words {
            Ok(words) => line(move || {
                tick.get();
                format!("{title}（{}）：{words}", ago(at))
            })
            .into_element(),
            Err(message) => failure(format!("{title}：{message}")).into_element(),
        }
    })
}

pub fn status(access: Access) -> impl IntoElement {
    let Access { store, checks, .. } = access;
    let tick = signal(0_u32);
    set_interval(TICK, move || tick.update(|n| *n += 1));
    let problem = computed(move || problem(access));
    let follow = move || {
        checks
            .relay
            .with(|c| c.as_ref().is_some_and(|c| c.follow_service))
    };
    let checking = computed(move || {
        checks.checking.get()
            || (!access.relay.get() && access.service.get() == ServiceAccess::Checking)
    });
    let ask = |label: &'static str| {
        button()
            .label(label)
            .small(true)
            .tone(ButtonTone::Secondary)
    };
    settings_group().child(
        cell()
            .child(
                view()
                    .gap(px(4.0))
                    .child(line(move || summary(access)))
                    .child(when(
                        move || problem.with(Option::is_some),
                        move || failure(move || problem.get().unwrap_or_default()),
                    ))
                    .child(answer("使用量", checks.usage, tick))
                    .child(answer("账号默认关联", checks.link, tick)),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(when(follow, move || {
                        button().label("改为跟随服务").small(true).on_press(move || {
                            store.set("skydive-media-mode", |c| {
                                c.ui.skydive_gateway.media_mode = SkydiveMediaMode::ServiceDefault;
                            });
                        })
                    }))
                    .child(
                        ask("检查连接")
                            .busy(checking)
                            .on_press(move || checks.check()),
                    )
                    .child(
                        ask("查看使用量")
                            .busy(checks.reading_usage)
                            .on_press(move || checks.read_usage()),
                    )
                    .child(
                        ask("刷新账号关联")
                            .busy(checks.reading_link)
                            .on_press(move || checks.read_link()),
                    ),
            ),
    )
}
