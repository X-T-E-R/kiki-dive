//! 受控设备: this machine, remote computers and phones.

use std::{cell::Cell, pin::Pin, rc::Rc};

use kiki_dive_runtime::config::{TargetDeviceConfig, TargetDeviceKind};
use kiki_desktop_core::commands::{
    self, CrossTargetsProbeDto, DaemonLifecycleState, DeviceReadiness, TargetKind, UuRemoteProbeDto,
};
use nsh_core::prelude::*;

use super::{
    Around, aside, caution, forgive, labeled, model, model::Device, part, problem, removal,
    reopen_when_refused,
};
use crate::{
    nav::Page,
    store::Store,
    ui::{
        ButtonTone, Icon, Tone, badge, button, cell, setting_row, settings_group, text_field,
    },
};

const FORM: &str = "devices-add";

/// Keeps a phone, or a computer, under `name`. One that is kept already gets the
/// name.
fn keep(store: Store, field: &'static str, phone: bool, name: String, address: String) {
    store.set(field, move |c| {
        let devices = &mut c.targets.devices;
        let (of, kind, what) = if phone {
            (TargetKind::AndroidPhone, TargetDeviceKind::Android, "android")
        } else {
            (TargetKind::RemoteDesktop, TargetDeviceKind::Remote, "remote")
        };
        let known = model::kept_at(devices, of, &address).map(|(id, _)| id.clone());
        if let Some(device) = known.and_then(|id| devices.get_mut(&id)) {
            device.label = name.clone();
            return;
        }
        let base = model::slug(&format!("{what}-{address}"));
        let id = model::unused(&base, |id| !devices.contains_key(id));
        devices.insert(
            id,
            TargetDeviceConfig {
                kind,
                label: name.clone(),
                serial: phone.then(|| address.clone()),
                provider: None,
                resource_id: (!phone).then(|| address.clone()),
                credential_ref: None,
            },
        );
    });
}

/// The form that adds a wireless phone. What is typed stays until it is kept.
/// Computers have none: only those found here can be worked, and nothing connects to
/// an address somebody types.
#[derive(Clone, Copy)]
pub struct Form {
    around: Around,
    open: Signal<bool>,
    name: Signal<SharedString>,
    address: Signal<SharedString>,
    connecting: Signal<bool>,
    /// Counts the times it was closed: what connects then is no longer waited for.
    /// Read after the page is gone as well.
    closed: Stored<Rc<Cell<u32>>>,
    error: Signal<Option<SharedString>>,
    /// Why the backend did not keep it.
    refused: Memo<Option<SharedString>>,
}

impl Form {
    pub fn new(around: Around) -> Self {
        let open = signal(false);
        Self {
            around,
            open,
            name: signal(SharedString::default()),
            address: signal(SharedString::default()),
            connecting: signal(false),
            closed: stored(Rc::default()),
            error: signal(None),
            refused: reopen_when_refused(around.store, FORM, move || open.set(true)),
        }
    }

    fn close(self) {
        self.closed.with(|n| n.set(n.get() + 1));
        batch(|| {
            self.connecting.set(false);
            self.open.set(false);
        });
    }

    fn show(self) {
        let store = self.around.store;
        forgive(store, FORM);
        batch(|| {
            if !self.open.get_untracked() {
                self.name.set(SharedString::default());
                self.address.set(SharedString::default());
            }
            self.error.set(None);
            self.open.set(true);
        });
        store.nav.go_to_field(Page::Devices, None, FORM);
    }

    /// Keeps the phone once it is connected.
    fn save(self) {
        if self.connecting.get_untracked() {
            return;
        }
        let Around { store, page, devices, .. } = self.around;
        forgive(store, FORM);
        self.error.set(None);
        let typed = |draft: Signal<SharedString>| draft.get_untracked().trim().to_owned();
        let (name, address) = (typed(self.name), typed(self.address));
        self.connecting.set(true);
        let closed = self.closed.get();
        let before = closed.get();
        let at = address.clone();
        let call = store.call(move |_| async move { commands::connect_wireless_phone(&at).await });
        store.task(async move {
            let connected = call.await;
            let shown = page.is_live();
            let wanted = closed.get() == before;
            match connected {
                Ok(phone) => {
                    if wanted {
                        if shown {
                            self.close();
                        }
                        let name = if name.is_empty() { phone.label } else { name };
                        keep(store, FORM, true, name, address);
                    }
                    if shown {
                        devices.refetch();
                    }
                }
                Err(message) if wanted && shown => batch(|| {
                    self.connecting.set(false);
                    self.error.set(Some(message.into()));
                }),
                Err(message) if wanted => store.fail(message),
                Err(_) => {}
            }
        });
    }

    fn view(self) -> impl IntoElement {
        let Self { name, address, connecting, error, refused, .. } = self;
        let field = move |draft: Signal<SharedString>| {
            text_field()
                .immediate(true)
                .disabled(connecting)
                .value(draft)
                .on_change(move |text: &SharedString| draft.set(text.clone()))
                .on_submit(move |_: &SharedString| self.save())
        };
        settings_group().id(FORM).title("连接无线手机").child(
            cell()
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .child(labeled(
                            "设备名称（可选）",
                            field(name).label("设备名称").placeholder("不填就用手机的型号"),
                        ))
                        .child(labeled(
                            "无线地址",
                            field(address)
                                .label("无线地址")
                                .mono(true)
                                .placeholder("手机「无线调试」里的地址，如 192.168.1.20:5555"),
                        )),
                )
                .child(problem(move || error.get().or_else(|| refused.get())))
                .child(
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            button()
                                .label(move || if connecting.get() { "正在连接…" } else { "连接并保存" })
                                .tone(ButtonTone::Primary)
                                .small(true)
                                .busy(connecting)
                                .on_press(move || self.save()),
                        )
                        .child(
                            button()
                                .label("取消")
                                .tone(ButtonTone::Quiet)
                                .small(true)
                                .on_press(move || self.close()),
                        ),
                ),
        )
    }
}

pub fn targets(around: Around, form: Form) -> impl IntoElement {
    let kept = around.store.setting(|c| c.targets.devices.clone());
    let of = move |phones: bool| {
        computed(move || {
            kept.with(|kept| {
                around.devices.with(|found| {
                    model::devices(found.map(|f| &f.cross_targets.devices[..]), kept, phones)
                })
            })
        })
    };
    let (remotes, phones) = (of(false), of(true));
    let remotes_error = unseen(around, remotes, |found| found.uu_remote.devices_error.as_ref());
    let phones_error = unseen(around, phones, |found| found.android_error.as_ref());
    view()
        .gap(px(14.0))
        .child(part("受控设备"))
        .child(settings_group().child(this_machine(around)))
        .child(
            settings_group()
                .title("远程电脑")
                .child(service(around))
                .child(rows(around, remotes))
                .child(when(
                    move || remotes_error.with(Option::is_some),
                    move || cell().child(caution(move || remotes_error.get())),
                ))
                .child(nothing(
                    around,
                    move || remotes.with(Vec::is_empty) && !served(around),
                    "没有检测到远程电脑，打开本机的远程桌面软件后会自动出现。",
                )),
        )
        .child(when(form.open, move || form.view()))
        .child(
            settings_group()
                .title("手机设备（Android）")
                .action(
                    button()
                        .label("添加无线手机")
                        .icon(Icon::Plus)
                        .tone(ButtonTone::Quiet)
                        .small(true)
                        .on_press(move || form.show()),
                )
                .child(rows(around, phones))
                .child(when(
                    move || phones_error.with(Option::is_some),
                    move || cell().child(caution(move || phones_error.get())),
                ))
                .child(nothing(
                    around,
                    move || phones.with(Vec::is_empty) && phones_error.with(Option::is_none),
                    "没有检测到手机，用数据线连上并打开 USB 调试后会自动出现。",
                )),
        )
}

/// Why not every device of a list could be looked for, unless each one in it says
/// so already.
fn unseen(
    around: Around,
    devices: Memo<Vec<Device>>,
    error: fn(&CrossTargetsProbeDto) -> Option<&String>,
) -> Memo<Option<SharedString>> {
    computed(move || {
        let error = around.devices.with(|found| error(&found?.cross_targets).cloned())?;
        let told = devices.with(|all| {
            !all.is_empty() && all.iter().all(|d| d.report.reason.as_ref() == Some(&error))
        });
        (!told).then(|| SharedString::from(error))
    })
}

/// What a list says while it is empty.
fn nothing(
    around: Around,
    empty: impl Fn() -> bool + 'static,
    found_none: &'static str,
) -> impl IntoElement {
    let devices = around.devices;
    when(empty, move || {
        cell().child(aside(move || {
            SharedString::from(match (devices.with(|d| d.is_some()), devices.loading()) {
                (true, _) => found_none,
                (false, true) => "正在检测…",
                (false, false) => "检测未完成，请刷新设备。",
            })
        }))
    })
}

fn this_machine(around: Around) -> impl IntoElement {
    let Around { store, devices, .. } = around;
    let state = computed(move || {
        store.lifecycle.with(|l| match l.state {
            DaemonLifecycleState::Takeover if l.connected => ("人工接管中", Tone::Teal),
            DaemonLifecycleState::Terminated if l.connected => ("已急停", Tone::Warn),
            _ if l.connected => ("可以使用", Tone::Ok),
            _ => ("未连接", Tone::Neutral),
        })
    });
    let unread = move || devices.with(|d| d?.monitors_error.clone().map(SharedString::from));
    setting_row()
        .id("devices-list")
        .title("本机电脑")
        .note(move || {
            let screens = devices.with(|d| d.map(|d| (d.monitors.len(), d.monitors_error.is_some())));
            match screens {
                Some((_, true)) => None,
                Some((0, _)) => Some("没有检测到显示器".into()),
                Some((n, _)) => Some(format!("已检测到 {n} 块显示器").into()),
                None if devices.loading() => Some("正在检测…".into()),
                None => Some("检测未完成，请刷新设备。".into()),
            }
        })
        .error(unread)
        .badge(
            badge()
                .label(move || state.get().0)
                .tone(move || state.get().1),
        )
        .child(
            button()
                .label("屏幕与专注")
                .icon(Icon::Monitor)
                .small(true)
                .on_press(move || store.nav.go(Page::Display)),
        )
}

/// What `read` finds of the software remote computers come through.
fn remote(around: Around, read: impl Fn(&UuRemoteProbeDto) -> bool) -> bool {
    around.devices.with(|found| found.is_some_and(|f| read(&f.cross_targets.uu_remote)))
}

fn served(around: Around) -> bool {
    remote(around, |r| r.bus_connected || r.cli_available)
}

/// The software on this machine remote computers come through.
fn service(around: Around) -> impl IntoElement {
    let name = computed(move || {
        around.devices.with(|found| {
            let name = found?.cross_targets.uu_remote.provider_name.as_deref()?.trim();
            (!name.is_empty()).then(|| SharedString::from(name.to_owned()))
        })
    });
    when(
        move || served(around),
        move || {
            setting_row()
                .title(move || name.get().unwrap_or_else(|| "远程桌面软件".into()))
                .badge(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(when(
                            move || remote(around, |r| r.bus_connected),
                            || badge().label("服务已连接").tone(Tone::Ok),
                        ))
                        .child(when(
                            move || remote(around, |r| r.cli_available),
                            || badge().label("可连接已配对电脑").tone(Tone::Ok),
                        )),
                )
                .child(aside("自动发现"))
        },
    )
}

fn rows(around: Around, devices: Memo<Vec<Device>>) -> impl IntoElement {
    each(
        devices,
        |device: &Device| device.report.id.clone(),
        move |device, _| row(around, device),
    )
}

/// A command on its way, as a row waits for it.
type Call = Pin<Box<dyn Future<Output = Result<(), String>>>>;

/// What the client of a paired computer is asked for.
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Join,
    Leave,
}

fn row(around: Around, device: ReadSignal<Device>) -> impl IntoElement {
    let store = around.store;
    let read = move |f: fn(&Device) -> bool| computed(move || device.with(f));
    let joined = read(|d| d.report.readiness == DeviceReadiness::ViaLocalDesktop);
    let working = signal(false);
    let refused = signal(None::<SharedString>);
    // Taken by the client, which does not say what became of it.
    let asked = signal(None::<Ask>);
    // From then until the next look is over.
    let looking = signal(false);
    effect(move || {
        if !around.devices.loading() {
            looking.set(false);
        }
    });
    let busy = computed(move || working.get() || looking.get());
    let hint = computed(move || match asked.get() {
        Some(Ask::Join) if !busy.get() && !joined.get() => Some("已发起连接"),
        Some(Ask::Leave) if !busy.get() && joined.get() => Some("已发起断开"),
        _ => None,
    });
    // The button that asks may go before the answer is there.
    let owner = Owner::current();
    let finish = move |call: Call, ask: Option<Ask>, undone: &'static str| {
        batch(|| {
            working.set(true);
            refused.set(None);
            asked.set(ask);
        });
        store.finish(owner, undone, call, move |done| {
            working.set(false);
            match done {
                Ok(()) => {
                    looking.set(true);
                    around.devices.refetch();
                }
                Err(message) => {
                    asked.set(None);
                    refused.set(Some(message.into()));
                }
            }
        });
    };
    let join_or_leave = move || {
        let Some(id) = device.with_untracked(|d| d.report.paired_id.clone()) else {
            return;
        };
        let leave = joined.get_untracked();
        let call = store.call(move |_| async move {
            if leave {
                commands::disconnect_uu_device(id).await
            } else {
                commands::connect_uu_device(id).await
            }
            .map(drop)
        });
        let (ask, undone) = if leave {
            (Ask::Leave, "断开电脑时出错")
        } else {
            (Ask::Join, "连接电脑时出错")
        };
        finish(Box::pin(call), Some(ask), undone);
    };
    let reconnect = move || {
        let Some(address) = device.with_untracked(|d| d.report.address.clone()) else {
            return;
        };
        let call = store.call(move |_| async move {
            commands::connect_wireless_phone(&address).await.map(drop)
        });
        finish(Box::pin(call), None, "重新连接手机时出错");
    };
    setting_row()
        .title(move || device.with(|d| SharedString::from(d.report.label.clone())))
        .note(move || device.with(|d| d.about().map(SharedString::from)))
        .error(refused)
        .badge(
            badge()
                .label(move || device.with(|d| d.state().0))
                .tone(move || device.with(|d| d.state().1)),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(when(
                    move || hint.with(Option::is_some),
                    move || aside(move || hint.get().unwrap_or_default()),
                ))
                .child(when(read(|d| d.report.paired_id.is_some()), move || {
                    button()
                        .label(move || {
                            match (busy.get(), asked.get(), joined.get()) {
                                (true, Some(Ask::Leave), _) => "正在断开…",
                                (true, ..) => "正在连接…",
                                (false, _, true) => "断开",
                                (false, _, false) => "连接",
                            }
                        })
                        .small(true)
                        .busy(busy)
                        .on_press(join_or_leave)
                }))
                .child(when(read(Device::can_reconnect), move || {
                    button()
                        .label(move || if busy.get() { "正在连接…" } else { "重新连接" })
                        .small(true)
                        .busy(busy)
                        .on_press(reconnect)
                }))
                .child(
                    when(read(|d| d.report.saved), move || {
                        let name = move || device.with(|d| d.report.label.clone().into());
                        removal(name, "确认移除", move || {
                            let id = device.with_untracked(|d| d.report.id.clone());
                            store.set("", move |c| {
                                c.targets.devices.remove(&id);
                            });
                        })
                    })
                    .otherwise(move || {
                        button()
                            .label("保存为常用设备")
                            .tone(ButtonTone::Quiet)
                            .small(true)
                            .on_press(move || {
                                let report = device.with_untracked(|d| d.report.clone());
                                if let Some(address) = report.address {
                                    let phone = report.kind == TargetKind::AndroidPhone;
                                    keep(store, "", phone, report.label, address);
                                }
                            })
                    }),
                ),
        )
}
