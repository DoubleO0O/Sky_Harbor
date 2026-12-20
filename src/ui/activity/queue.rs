//! The queue owns the identity of every visible cancellation action. A window
//! can cancel its running batch, or its first waiting batch if another window
//! has the worker. Completing a batch never transfers an old button's intent.
use super::{Batch, Id, Progress};
use sky_harbor::fs_ops::Control;
use std::collections::VecDeque;

const MAX_WAITING: usize = 64;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_HISTORY: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket(u64);

impl std::fmt::Display for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

struct Running {
    ticket: Ticket,
    window: Id,
    title: &'static str,
    total: usize,
    control: Control,
    progress: Option<Progress>,
}

#[derive(Default)]
pub(in crate::ui) struct Queue {
    serial: u64,
    waiting: VecDeque<(Ticket, Batch)>,
    running: Option<Running>,
    pub(super) history: VecDeque<String>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum State {
    Waiting,
    Running(Option<Progress>),
    Cancelling,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Status {
    pub ticket: Ticket,
    pub title: &'static str,
    pub total: usize,
    pub state: State,
    pub more: usize,
}

pub(super) enum Cancel {
    Stale,
    Requested,
    Removed(Batch),
}

impl Queue {
    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.waiting.is_empty()
    }

    pub fn uses(&self, window: Id) -> bool {
        self.status(window).is_some()
    }

    pub(super) fn push(&mut self, batch: Batch) -> bool {
        if batch.items.is_empty() || self.waiting.len() >= MAX_WAITING {
            return false;
        }
        let Some(next) = self.serial.checked_add(1) else {
            return false;
        };
        self.serial = next;
        self.waiting.push_back((Ticket(next), batch));
        true
    }

    pub(super) fn start(&mut self) -> Option<(Ticket, Batch, Control)> {
        if self.running.is_some() {
            return None;
        }
        let (ticket, batch) = self.waiting.pop_front()?;
        let control = Control::default();
        self.running = Some(Running {
            ticket,
            window: batch.target.window,
            title: batch.title,
            total: batch.items.len(),
            progress: None,
            control: control.clone(),
        });
        Some((ticket, batch, control))
    }

    pub(super) fn status(&self, window: Id) -> Option<Status> {
        let mut waiting = self
            .waiting
            .iter()
            .filter(|(_, b)| b.target.window == window);
        if let Some(r) = self.running.as_ref().filter(|r| r.window == window) {
            return Some(Status {
                ticket: r.ticket,
                title: r.title,
                total: r.total,
                state: if r.control.is_cancelled() {
                    State::Cancelling
                } else {
                    State::Running(r.progress)
                },
                more: waiting.count(),
            });
        }
        let (ticket, batch) = waiting.next()?;
        Some(Status {
            ticket: *ticket,
            title: batch.title,
            total: batch.items.len(),
            state: State::Waiting,
            more: waiting.count(),
        })
    }

    pub(super) fn accepts(&self, ticket: Ticket) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| r.ticket == ticket && !r.control.is_cancelled())
    }

    pub(super) fn progress(&mut self, ticket: Ticket, p: Progress) -> bool {
        let Some(r) = self
            .running
            .as_mut()
            .filter(|r| r.ticket == ticket && !r.control.is_cancelled())
        else {
            return false;
        };
        r.progress = Some(p);
        true
    }

    pub(super) fn cancel(&mut self, window: Id, ticket: Ticket) -> Cancel {
        let Some(current) = self.status(window).filter(|s| s.ticket == ticket) else {
            return Cancel::Stale;
        };
        match current.state {
            State::Cancelling => Cancel::Stale,
            State::Running(_) => {
                if let Some(r) = self.running.as_ref() {
                    r.control.cancel();
                    return Cancel::Requested;
                }
                Cancel::Stale
            }
            State::Waiting => self
                .waiting
                .iter()
                .position(|(id, _)| *id == ticket)
                .and_then(|index| self.waiting.remove(index))
                .map_or(Cancel::Stale, |(_, batch)| Cancel::Removed(batch)),
        }
    }

    pub(super) fn finish(&mut self, ticket: Ticket) -> bool {
        self.running.take_if(|r| r.ticket == ticket).is_some()
    }

    pub(super) fn record(&mut self, detail: String) {
        self.history.push_front(detail);
        self.history.truncate(MAX_HISTORY);
        let mut size = 0usize;
        self.history.retain(|r| {
            size = size.saturating_add(r.len());
            size <= MAX_HISTORY_BYTES || r.len() == size
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::{
        fs_ops::{Operation, Transfer},
        jobs::Job,
        navigation::Target,
    };

    fn batch(window: Id, title: &'static str) -> Batch {
        Batch {
            target: Target {
                window,
                pane: 0,
                tab: 1,
            },
            title,
            items: vec![Job::Transfer {
                task: Transfer::new("from", "to", Operation::Copy),
                copy_labels: false,
            }],
            selection: None,
        }
    }

    #[test]
    fn an_old_cancel_only_applies_to_its_original_running_batch() {
        let mut q = Queue::default();
        assert!(q.push(batch(1, "A1")));
        let (first, _, ctl) = q.start().unwrap();
        assert!(q.push(batch(1, "A2")));
        let s = q.status(1).unwrap();
        assert_eq!((s.title, s.more, s.ticket), ("A1", 1, first));
        assert!(q.start().is_none());
        assert!(matches!(q.cancel(2, first), Cancel::Stale));
        assert!(!ctl.is_cancelled());
        let p = Progress {
            current: 1,
            total: 1,
            staged: 7,
        };
        assert!(q.progress(first, p));
        assert!(matches!(q.status(1).unwrap().state, State::Running(Some(p)) if p.staged == 7));
        assert!(matches!(q.cancel(1, first), Cancel::Requested));
        assert!(ctl.is_cancelled());
        assert!(!q.accepts(first));
        assert!(!q.progress(first, p));
        assert!(matches!(q.cancel(1, first), Cancel::Stale));
        assert!(matches!(q.status(1).unwrap().state, State::Cancelling));
        assert!(q.finish(first));
        let (next, _, ctl) = q.start().unwrap();
        assert_ne!(next, first);
        assert!(!q.finish(first));
        assert!(matches!(q.cancel(1, first), Cancel::Stale));
        assert!(!q.progress(first, p));
        assert!(!ctl.is_cancelled());
        assert!(q.accepts(next));
        assert_eq!(q.status(1).unwrap().title, "A2");
        assert!(q.finish(next));
        assert!(!q.busy());
    }

    #[test]
    fn finishing_a_does_not_hide_its_waiting_work_while_b_runs() {
        let mut q = Queue::default();
        for (w, t) in [(1, "A1"), (2, "B1"), (1, "A2"), (1, "A3")] {
            assert!(q.push(batch(w, t)));
        }
        let (a1, _, _) = q.start().unwrap();
        assert_eq!(q.status(1).unwrap().more, 2);
        assert_eq!(q.status(2).unwrap().more, 0);
        assert!(q.finish(a1));
        let (b1, _, ctl) = q.start().unwrap();
        let a2 = q.status(1).unwrap();
        assert!(matches!(a2.state, State::Waiting));
        assert_eq!((a2.title, a2.more), ("A2", 1));
        assert!(matches!(q.cancel(1, b1), Cancel::Stale));
        assert!(matches!(q.cancel(1, a2.ticket),Cancel::Removed(b) if b.title=="A2"));
        assert!(matches!(q.cancel(1, a2.ticket), Cancel::Stale));
        assert!(!ctl.is_cancelled());
        assert!(q.uses(1) && q.uses(2));
        let a3 = q.status(1).unwrap();
        assert_eq!((a3.title, a3.more), ("A3", 0));
        assert!(q.finish(b1));
        assert!(!q.uses(2));
        let (running, _, ctrl) = q.start().unwrap();
        assert_eq!(running, a3.ticket);
        assert!(matches!(q.cancel(1, a3.ticket), Cancel::Requested));
        assert!(ctrl.is_cancelled());
        assert!(q.finish(running));
        assert!(!q.busy());
    }

    #[test]
    fn rejected_batches_and_delayed_clicks_never_advance_the_queue() {
        let mut q = Queue::default();
        let mut empty = batch(2, "empty");
        empty.items.clear();
        assert!(!q.push(empty));
        for _ in 0..MAX_WAITING {
            assert!(q.push(batch(1, "waiting")));
        }
        let s = q.status(1).unwrap();
        assert!(!q.push(batch(2, "overflow")));
        assert!(!q.uses(2));
        assert!(matches!(q.cancel(1, s.ticket), Cancel::Removed(_)));
        assert!(matches!(q.cancel(1, s.ticket), Cancel::Stale));
        assert_eq!(q.status(1).unwrap().more, MAX_WAITING - 2);
        assert!(q.push(batch(2, "retry")));
        assert!(q.uses(2));
    }

    #[test]
    fn late_results_after_cancellation_cannot_retarget_another_window() {
        let mut q = Queue::default();
        assert!(q.push(batch(1, "A")));
        let (a, _, control) = q.start().unwrap();
        assert!(q.push(batch(2, "B")));
        let b = q.status(2).unwrap().ticket;
        assert!(matches!(q.cancel(1, a), Cancel::Requested));
        assert!(control.is_cancelled());
        assert!(!q.finish(b));
        assert!(q.uses(1));
        assert!(q.finish(a));
        let (current, _, control) = q.start().unwrap();
        assert_eq!(current, b);
        assert!(!q.accepts(a));
        assert!(!q.finish(a));
        assert!(q.accepts(b));
        assert!(!control.is_cancelled());
        assert!(!q.uses(1));
    }

    #[test]
    fn disconnected_worker_and_cancelled_waiter_have_different_histories() {
        use super::super::{Incomplete, interrupted_entry, status_text};
        let mut q = Queue::default();
        let mut first = batch(1, "复制");
        first.items = vec![
            Job::Transfer {
                task: Transfer::new("old\nname", "new\nname", Operation::Copy),
                copy_labels: false,
            };
            130
        ];
        assert!(q.push(first));
        let (ticket, running, _) = q.start().unwrap();
        assert!(q.push(batch(1, "新建")));
        assert!(q.push(batch(2, "恢复")));
        let waiting = q.status(2).unwrap();
        let Cancel::Removed(unstarted) = q.cancel(2, waiting.ticket) else {
            panic!()
        };
        let (summary, detail) = interrupted_entry(
            waiting.ticket,
            unstarted.title,
            &unstarted.items,
            Incomplete::NotStarted,
        );
        assert!(summary.contains("已取消") && summary.contains("1 项未开始"));
        assert!(detail.contains("from") && detail.contains("原定目标 to"));
        q.record(detail);
        assert!(q.finish(ticket));
        let (summary, detail) = interrupted_entry(
            ticket,
            running.title,
            &running.items,
            Incomplete::Interrupted,
        );
        assert!(summary.contains("130 项结果待核对"));
        assert!(!detail.contains("已取消") && !detail.contains("完成"));
        assert_eq!(detail.matches(r"old\nname").count(), 128);
        assert_eq!(detail.matches(r"new\nname").count(), 128);
        assert!(detail.contains("另有 2 项未列出"));
        q.record(detail);
        assert_eq!(q.history.len(), 2);
        let next = q.status(1).unwrap();
        assert!(status_text(next).contains("新建  ·  等待中"));
        assert!(!q.finish(ticket));
        assert_eq!(q.start().unwrap().0, next.ticket);
    }

    #[test]
    fn history_keeps_the_latest_batch_and_caps_older_details() {
        let mut q = Queue::default();
        for i in 0..=MAX_HISTORY {
            q.record(i.to_string());
        }
        assert_eq!(q.history.len(), MAX_HISTORY);
        assert_eq!(q.history.back().unwrap(), "1");
        q.record("z".repeat(MAX_HISTORY_BYTES));
        assert_eq!(q.history.len(), 1);
        q.record("next".into());
        assert_eq!(q.history.len(), 1);
        assert_eq!(q.history[0], "next");
    }
}
