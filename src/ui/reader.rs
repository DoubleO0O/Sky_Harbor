//! Reuse one directory reader when idle. A second pane, slow mount or
//! cancelled job must never hold up a new request.
use std::{
    cell::OnceCell,
    sync::mpsc::{self, SyncSender, TrySendError},
    thread,
};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(super) struct Reader(OnceCell<Option<SyncSender<Job>>>);

fn reader() -> Option<SyncSender<Job>> {
    let (tx, rx) = mpsc::sync_channel::<Job>(0);
    thread::Builder::new()
        .name("harbor-list".into())
        .spawn(move || {
            while let Ok(read) = rx.recv() {
                read();
            }
        })
        .ok()?;
    Some(tx)
}

impl Reader {
    pub(super) fn schedule(&self, read: impl FnOnce() + Send + 'static) {
        let job: Job = Box::new(read);
        // The first request can race startup. As with a busy reader we
        // let GIO handle it instead of waiting for the receiver on GTK.
        let other = match self.0.get_or_init(reader) {
            None => job,
            Some(tx) => match tx.try_send(job) {
                Ok(()) => return,
                Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => job,
            },
        };
        gtk::gio::spawn_blocking(other);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sky_harbor::fs_ops::Control;
    use std::{sync::mpsc::TryRecvError, time::Duration};

    const DEADLINE: Duration = Duration::from_secs(10);

    fn run_once(reader: &Reader) -> thread::ThreadId {
        let (tx, rx) = mpsc::channel();
        reader.schedule(move || tx.send(thread::current().id()).unwrap());
        let id = rx.recv_timeout(DEADLINE).unwrap();
        assert_ne!(id, thread::current().id());
        id
    }

    #[test]
    fn missing_or_disconnected_worker_still_delivers_each_read() {
        let (tx, rx) = mpsc::sync_channel::<Job>(0);
        drop(rx);
        for state in [None, Some(tx)] {
            let reader = Reader(OnceCell::from(state));
            run_once(&reader);
            run_once(&reader);
        }
    }

    #[test]
    fn startup_cannot_queue_work_and_drop_disconnects_the_receiver() {
        let (tx, rx) = mpsc::sync_channel(0);
        let reader = Reader(OnceCell::from(Some(tx)));
        run_once(&reader);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        drop(reader);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn busy_cancelled_read_neither_serializes_the_next_pane_nor_retires_the_worker() {
        let tx = reader().unwrap();
        let reader = Reader(OnceCell::from(Some(tx.clone())));
        let (entered, started) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let cancel = Control::default();
        let task = cancel.clone();
        // A blocking handoff is used only in the test to put the reader in a
        // known state. Simulate a mount that cannot observe cancellation yet.
        tx.send(Box::new(move || {
            entered.send(thread::current().id()).unwrap();
            waiting.recv_timeout(DEADLINE).unwrap();
            finished.send(task.is_cancelled()).unwrap();
        }))
        .unwrap();
        let busy = started.recv_timeout(DEADLINE).unwrap();
        assert!(matches!(
            tx.try_send(Box::new(|| unreachable!())),
            Err(TrySendError::Full(_))
        ));
        cancel.cancel();
        assert_ne!(run_once(&reader), busy);
        assert_eq!(done.try_recv(), Err(TryRecvError::Empty));
        release.send(()).unwrap();
        assert!(done.recv_timeout(DEADLINE).unwrap());

        let (again, reused) = mpsc::channel();
        tx.send(Box::new(move || {
            again.send(thread::current().id()).unwrap()
        }))
        .unwrap();
        assert_eq!(reused.recv_timeout(DEADLINE).unwrap(), busy);
    }
}
