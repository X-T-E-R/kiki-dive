//! The app's own floating windows. Screenshots leave them out, as they do the HUD.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// The windows to leave out, by their window number.
#[derive(Clone, Default)]
pub(super) struct AppWindows {
    pub ids: Vec<u32>,
    /// Counts the windows that came. A filter made before the last of them came
    /// still shows it; one made before a window went is as good as a new one.
    pub generation: u64,
}

impl AppWindows {
    fn add(&mut self, id: u32) {
        if !self.ids.contains(&id) {
            self.generation += 1;
        }
        self.ids.push(id);
    }

    fn remove(&mut self, id: u32) {
        if let Some(at) = self.ids.iter().position(|&other| other == id) {
            self.ids.swap_remove(at);
        }
    }
}

static WINDOWS: Mutex<AppWindows> = Mutex::new(AppWindows {
    ids: Vec::new(),
    generation: 0,
});

fn windows() -> MutexGuard<'static, AppWindows> {
    WINDOWS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn current() -> AppWindows {
    windows().clone()
}

/// Keeps a window of this process out of the screenshots this process takes,
/// until it is dropped.
#[derive(Debug)]
pub struct KeptOut(u32);

impl KeptOut {
    /// `window` is the number the window server knows it by.
    #[must_use]
    pub fn new(window: u32) -> Self {
        windows().add(window);
        Self(window)
    }

    /// Whether `window` is kept out.
    #[must_use]
    pub fn covers(window: u32) -> bool {
        windows().ids.contains(&window)
    }
}

impl Drop for KeptOut {
    fn drop(&mut self) {
        windows().remove(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_window_that_comes_makes_older_filters_useless() {
        let mut windows = AppWindows::default();
        let mut after = |change: fn(&mut AppWindows)| {
            change(&mut windows);
            (windows.ids.clone(), windows.generation)
        };
        assert_eq!(after(|w| w.add(7)), (vec![7], 1));
        assert_eq!(after(|w| w.add(9)), (vec![7, 9], 2));
        assert_eq!(after(|w| w.remove(7)), (vec![9], 2));
        assert_eq!(after(|w| w.remove(7)), (vec![9], 2));
        // One hold takes the place of another: it was out all along.
        assert_eq!(after(|w| w.add(9)), (vec![9, 9], 2));
        assert_eq!(after(|w| w.remove(9)), (vec![9], 2));
        assert_eq!(after(|w| w.remove(9)), (vec![], 2));
        assert_eq!(after(|w| w.add(9)), (vec![9], 3));
    }
}
