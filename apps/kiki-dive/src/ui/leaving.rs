use std::rc::Rc;

use nsh_core::prelude::*;

use crate::store::Store;

/// Has `take` called before the page goes while a field is `focused`. One that
/// is gone tells nothing any more, and what was typed in it would be lost.
pub fn on_leaving(focused: Signal<bool>, take: impl Fn() + Copy + 'static) {
    let Some(typing) = use_context::<Store>().map(|store| store.nav.typing) else {
        return;
    };
    effect(move || {
        if !focused.get() {
            return;
        }
        let own: Rc<dyn Fn()> = Rc::new(take);
        typing.replace(Some(own.clone()));
        cleanup(move || {
            typing.with(|typing| {
                // The next field may have the focus already.
                if typing.as_ref().is_some_and(|other| Rc::ptr_eq(other, &own)) {
                    *typing = None;
                }
            });
        });
    });
}
