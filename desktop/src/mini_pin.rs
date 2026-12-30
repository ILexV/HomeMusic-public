//! Synchronize Explorer only when the visible player window or its mode changes.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct MiniPin {
    requested: Option<(isize, bool)>,
    owned: Option<isize>,
    retry_at: Option<Instant>,
}

impl MiniPin {
    pub(super) fn sync<E: std::fmt::Display>(
        &mut self,
        hwnd: Option<isize>,
        mini: bool,
        set_pinned: impl FnOnce(isize, bool) -> Result<bool, E>,
    ) {
        let Some(hwnd) = hwnd else {
            // Restoring from the tray can recreate Explorer's view, even for the same HWND.
            self.requested = None;
            return;
        };
        let new_request = self.requested != Some((hwnd, mini));
        if !new_request && self.retry_at.is_none_or(|at| Instant::now() < at)
        {
            return;
        }
        self.requested = Some((hwnd, mini));
        self.retry_at = None;
        if self.owned != Some(hwnd) {
            self.owned = None;
            if !mini { return; }
        }
        match set_pinned(hwnd, mini) {
            Ok(true) if mini => self.owned = Some(hwnd),
            Ok(_) if !mini => self.owned = None,
            Ok(_) => {} // Already pinned by the user: don't claim it.
            Err(err) => {
                // The HWND can exist before Explorer registers its view.
                eprintln!("Virtual desktop pin: {err}");
                if new_request {
                    self.retry_at = Some(Instant::now() + Duration::from_secs(2));
                }
            }
        }
    }
}

#[cfg(windows)]
pub(super) mod explorer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_only_our_pin_and_reapplies_after_tray_restore() {
        let mut watch = MiniPin::default();
        let pinned = std::cell::Cell::new(false);
        let set = |_, pin| Ok::<_, &str>(pinned.replace(pin) != pin);
        watch.sync(Some(1), true, set); // Restored session starts in mini.
        assert!(pinned.get());
        watch.sync(None, true, set);
        pinned.set(false); // Explorer discarded the hidden view.
        watch.sync(Some(2), true, set);
        assert!(pinned.get());
        watch.sync(Some(2), false, set);
        assert!(!pinned.get());

        pinned.set(true); // The user pinned the window in Task View.
        watch.sync(Some(2), true, set);
        watch.sync(Some(2), false, set);
        assert!(pinned.get());
    }
}
