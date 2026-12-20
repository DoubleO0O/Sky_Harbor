//! One in-flight device scan. Monitor events invalidate its result, while
//! overlapping checks wait for the next scan instead of using an old list.
use super::{Desktop, Inventory};
use futures_channel::oneshot;
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    io,
    path::PathBuf,
    time::Duration,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Scanning,
    Invalidated,
    Scheduled,
    Ready,
}

#[derive(Default)]
pub(in crate::ui) struct Discovery {
    phase: Cell<Phase>,
    state_loaded: Cell<bool>,
    waiting: RefCell<Vec<oneshot::Sender<bool>>>,
    pub(super) operating: RefCell<BTreeSet<PathBuf>>,
}

impl Discovery {
    fn request(&self) -> bool {
        match self.phase.get() {
            Phase::Idle | Phase::Ready => {
                self.phase.set(Phase::Scanning);
                true
            }
            Phase::Scanning | Phase::Invalidated => {
                self.phase.set(Phase::Invalidated);
                false
            }
            Phase::Scheduled => false,
        }
    }

    fn finish(&self, success: bool) -> Option<Vec<oneshot::Sender<bool>>> {
        if self.phase.get() == Phase::Invalidated {
            self.phase.set(Phase::Scheduled);
            return None;
        }
        self.phase
            .set(if success { Phase::Ready } else { Phase::Idle });
        Some(self.waiting.take())
    }

    fn subscribe(&self) -> Option<oneshot::Receiver<bool>> {
        let mut waiting = self.waiting.borrow_mut();
        waiting.retain(|w| !w.is_canceled());
        if waiting.len() >= 64 {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        waiting.push(tx);
        Some(rx)
    }

    fn can_start(&self, expired: bool) -> bool {
        self.state_loaded.get()
            && (expired || matches!(self.phase.get(), Phase::Idle | Phase::Ready))
    }

    async fn verified(&self, mut done: oneshot::Receiver<bool>) -> bool {
        while done.await == Ok(true) {
            match self.phase.get() {
                Phase::Ready => return true,
                Phase::Idle => return false,
                _ => {
                    // Another event arrived after the send, before this
                    // future woke. Join its probe without invalidating it.
                    let Some(next) = self.subscribe() else {
                        return false;
                    };
                    done = next;
                }
            }
        }
        false
    }
}

impl Desktop {
    pub(in crate::ui) fn refresh_devices(&self) {
        if self.discovery.request() {
            self.scan_devices();
        }
    }

    fn scan_devices(&self) {
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(Inventory::discover)
                .await
                .unwrap_or_else(|_| Err(io::Error::other("设备探测意外停止")));
            if let Some(d) = weak.upgrade() {
                d.devices_scanned(result);
            }
        });
    }

    pub(in crate::ui) fn device_startup(&self) {
        self.discovery.state_loaded.set(true);
        self.start_if_ready(false);
        if self.ready.get() {
            return;
        }
        // Slow drives and continual invalidations must not indefinitely
        // hide the first window. Until discovery succeeds no path is online.
        let weak = self.weak.clone();
        let guard = self.app.hold();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            if let Some(d) = weak.upgrade() {
                d.start_if_ready(true);
            }
            drop(guard);
        });
    }

    fn start_if_ready(&self, expired: bool) {
        if self.ready.get() || !self.discovery.can_start(expired) {
            return;
        }
        if self.discovery.phase.get() != Phase::Ready {
            self.inventory.replace(Inventory::unavailable());
            self.boot_notice.borrow_mut().get_or_insert_with(|| {
                "暂时无法核对设备，已暂停打开目录。请按 F5 刷新后再继续。".into()
            });
        }
        self.ready.set(true);
        self.route();
    }

    fn devices_scanned(&self, result: io::Result<Inventory>) {
        let Some(waiting) = self.discovery.finish(result.is_ok()) else {
            let weak = self.weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                if let Some(d) = weak.upgrade() {
                    d.discovery.phase.set(Phase::Scanning);
                    d.scan_devices();
                }
            });
            return;
        };
        let ok = result.is_ok();
        let inventory = result.unwrap_or_else(|_| Inventory::unavailable());
        if self.ready.get() {
            self.install_inventory(inventory);
            if !ok {
                self.alert_active("无法核对设备，已暂停打开目录。请按 F5 刷新");
            }
        } else {
            self.inventory.replace(inventory);
            self.start_if_ready(false);
        }
        for sender in waiting {
            let _ = sender.send(ok);
        }
    }

    pub(in crate::ui) async fn verify_devices(&self) -> bool {
        self.await_inventory(true).await
    }

    // Multiple readers may all notice the same expired snapshot. Join an
    // in-flight probe instead of invalidating one another's work.
    pub(in crate::ui) async fn recheck_mounts(&self) -> bool {
        self.await_inventory(false).await
    }

    async fn await_inventory(&self, fresh: bool) -> bool {
        let Some(done) = self.discovery.subscribe() else {
            return false;
        };
        if fresh || matches!(self.discovery.phase.get(), Phase::Idle | Phase::Ready) {
            self.refresh_devices();
        }
        glib::future_with_timeout(Duration::from_secs(6), self.discovery.verified(done))
            .await
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidated_scans_never_publish_but_the_first_window_has_a_deadline() {
        let scan = Discovery::default();
        assert!(scan.request());
        assert!(!scan.can_start(true));
        scan.state_loaded.set(true);
        let mut first = scan.subscribe().unwrap();
        for _ in 0..100 {
            assert!(!scan.request());
            assert!(scan.finish(true).is_none());
            assert!(!scan.request());
            assert_eq!(scan.phase.get(), Phase::Scheduled);
            assert_eq!(first.try_recv(), Ok(None));
            assert!(!scan.can_start(false));
            assert!(scan.can_start(true));
            scan.phase.set(Phase::Scanning);
        }
        let mut last = scan.subscribe().unwrap();
        let waiting = scan.finish(true).unwrap();
        assert_eq!(waiting.len(), 2);
        for done in waiting {
            done.send(true).unwrap();
        }
        assert_eq!(first.try_recv(), Ok(Some(true)));
        assert_eq!(last.try_recv(), Ok(Some(true)));
        assert_eq!(scan.phase.get(), Phase::Ready);
        assert!(scan.can_start(false));
    }

    #[test]
    fn cancelled_and_excess_waiters_cannot_invalidate_other_results() {
        let scan = Discovery::default();
        assert!(scan.request());
        let mut waiting: Vec<_> = (0..64).map(|_| scan.subscribe().unwrap()).collect();
        assert!(scan.subscribe().is_none());
        waiting.pop();
        let mut last = scan.subscribe().unwrap();
        assert_eq!(scan.phase.get(), Phase::Scanning);
        for tx in scan.finish(false).unwrap() {
            tx.send(false).unwrap();
        }
        assert_eq!(last.try_recv(), Ok(Some(false)));
        assert_eq!(scan.phase.get(), Phase::Idle);
        assert!(scan.request());
        assert!(scan.finish(true).unwrap().is_empty());
    }

    #[test]
    fn a_superseded_notification_joins_the_new_scan_without_restarting_it() {
        let scan = Discovery::default();
        let rx = scan.subscribe().unwrap();
        scan.request();
        scan.finish(true)
            .unwrap()
            .pop()
            .unwrap()
            .send(true)
            .unwrap();
        assert!(scan.request());
        let mut task = std::pin::pin!(scan.verified(rx));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(task.as_mut().poll(&mut context).is_pending());
        assert_eq!(scan.phase.get(), Phase::Scanning);
        let tx = scan.finish(true).unwrap().pop().unwrap();
        tx.send(true).unwrap();
        assert!(matches!(
            task.as_mut().poll(&mut context),
            std::task::Poll::Ready(true)
        ));
    }
}
