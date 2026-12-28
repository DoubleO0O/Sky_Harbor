//! A transfer owns its workers. Only the descriptor sync can run concurrently.
//! Every worker has at most one file until the whole group has been collected.
use super::{Control, Failure, PENDING_FILES, PendingFile};
use std::{
    io,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
};

const PARALLEL_MIN: usize = 8;

struct Lane {
    submit: SyncSender<PendingFile>,
    finished: Receiver<(PendingFile, Result<(), Failure>)>,
    worker: thread::JoinHandle<()>,
}

fn sync_file(item: &PendingFile, control: &Control) -> Result<(), Failure> {
    control.check()?;
    item.file.sync_all()?;
    Ok(())
}

impl Lane {
    fn start(control: &Control) -> io::Result<Self> {
        let (submit, tasks) = mpsc::sync_channel::<PendingFile>(1);
        let (results, finished) = mpsc::sync_channel(1);
        let control = control.clone();
        let worker = thread::Builder::new()
            .name("harbor-sync".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                while let Ok(item) = tasks.recv() {
                    let status = sync_file(&item, &control);
                    if results.send((item, status)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            submit,
            finished,
            worker,
        })
    }
}

pub(super) struct FileSync {
    control: Control,
    lanes: Vec<Lane>,
    limit: usize,
}

impl FileSync {
    pub(super) fn new(control: &Control) -> Self {
        Self {
            control: control.clone(),
            lanes: Vec::new(),
            limit: PENDING_FILES - 1,
        }
    }

    fn grow(&mut self, wanted: usize, mut start: impl FnMut(&Control) -> io::Result<Lane>) {
        while self.lanes.len() < wanted.min(self.limit) {
            match start(&self.control) {
                Ok(lane) => self.lanes.push(lane),
                // No descriptor was handed off. Use the caller for the rest
                // of this transfer without trying to start a thread each batch.
                Err(_) => self.limit = self.lanes.len(),
            }
        }
    }

    pub(super) fn flush(&mut self, files: &mut Vec<PendingFile>) -> Result<(), Failure> {
        self.control.check()?;
        if files.len() < PARALLEL_MIN {
            return files.iter().try_for_each(|f| sync_file(f, &self.control));
        }
        self.grow(files.len() - 1, Lane::start);
        let busy = self.lanes.len().min(files.len() - 1);
        let result = self.dispatch(files, busy);
        if result.is_err() {
            // Even a disconnected channel must leave no outstanding I/O
            // when the caller starts cleaning up the private staging tree.
            self.shutdown();
        }
        result
    }

    fn dispatch(&self, files: &mut Vec<PendingFile>, busy: usize) -> Result<(), Failure> {
        let lost = || io::Error::other("同步文件的任务异常退出");
        let workers = &self.lanes[..busy];
        let local = files.len() - busy;
        for (lane, item) in workers.iter().zip(files.drain(local..)) {
            lane.submit.send(item).map_err(|_| lost())?;
        }
        // Only jobs not handed off run here. Never retry a failed fsync:
        // a second call can report success after consuming a writeback error.
        let mut result = files.iter().try_for_each(|f| sync_file(f, &self.control));
        for lane in workers {
            let (item, status) = lane.finished.recv().map_err(|_| lost())?;
            files.push(item);
            result = result.and(status);
        }
        result.and_then(|()| self.control.check())
    }

    fn shutdown(&mut self) {
        for lane in self.lanes.drain(..) {
            drop(lane.submit);
            drop(lane.finished);
            let _ = lane.worker.join();
        }
    }
}

impl Drop for FileSync {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::Stamp;
    use std::{
        fs::File,
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::net::UnixStream,
        },
        path::PathBuf,
    };

    fn pending(count: usize) -> Vec<PendingFile> {
        (0..count)
            .map(|n| {
                let file = tempfile::tempfile().unwrap();
                PendingFile {
                    stamp: Stamp::from_metadata(&file.metadata().unwrap()),
                    file,
                    path: PathBuf::from(n.to_string()),
                    digest: [n as u8; 32],
                }
            })
            .collect()
    }

    fn reject_sync(item: &mut PendingFile) {
        // A socket is a real descriptor that always rejects fsync on Linux.
        let (socket, _other) = UnixStream::pair().unwrap();
        item.file = File::from(OwnedFd::from(socket));
    }

    #[test]
    fn a_sync_error_in_any_lane_fails_the_batch() {
        for index in [0, 1, 5, 13, 25, PENDING_FILES - 1] {
            let mut pool = FileSync::new(&Control::default());
            pool.flush(&mut pending(PENDING_FILES)).unwrap();
            let mut files = pending(PENDING_FILES);
            reject_sync(&mut files[index]);
            assert!(matches!(pool.flush(&mut files), Err(Failure::Io(_))));
            assert!(pool.lanes.is_empty());
        }
    }

    #[test]
    fn an_odd_tail_and_cancelled_batches_are_checked() {
        for n in [1, 7, 8, 9, 17, 31, 32] {
            let control = Control::default();
            let mut pool = FileSync::new(&control);
            pool.flush(&mut pending(n)).unwrap();
            if n < PARALLEL_MIN {
                assert!(pool.lanes.is_empty());
            }
            control.cancel();
            assert!(matches!(
                pool.flush(&mut pending(n)),
                Err(Failure::Cancelled)
            ));
        }
    }

    #[test]
    fn workers_are_reused_and_each_generation_keeps_its_descriptor() {
        let mut pool = FileSync::new(&Control::default());
        pool.flush(&mut pending(PENDING_FILES)).unwrap();
        let ids = |pool: &FileSync| {
            pool.lanes
                .iter()
                .map(|l| l.worker.thread().id())
                .collect::<Vec<_>>()
        };
        let original = ids(&pool);
        assert_eq!(original.len(), PENDING_FILES - 1);
        for n in [PENDING_FILES, 7, 13, 1, 25, 8, 31, PENDING_FILES] {
            let mut files = pending(n);
            let expected: Vec<_> = files
                .iter()
                .map(|v| (v.file.as_raw_fd(), v.stamp))
                .collect();
            pool.flush(&mut files).unwrap();
            assert_eq!(ids(&pool), original);
            assert_eq!(files.len(), n);
            for (i, item) in files.iter().enumerate() {
                let stamp = Stamp::from_metadata(&item.file.metadata().unwrap());
                assert_eq!((item.file.as_raw_fd(), stamp), expected[i]);
                assert_eq!(item.stamp, stamp);
                assert_eq!(item.path, PathBuf::from(i.to_string()));
                assert_eq!(item.digest, [i as u8; 32]);
            }
        }
    }

    #[test]
    fn a_thread_limit_never_skips_the_local_tail_or_retries_failed_io() {
        for allowed in [0, 2] {
            let mut pool = FileSync::new(&Control::default());
            let mut attempts = 0;
            pool.grow(8, |control| {
                attempts += 1;
                if attempts <= allowed {
                    Lane::start(control)
                } else {
                    Err(io::ErrorKind::ResourceBusy.into())
                }
            });
            assert_eq!(attempts, allowed + 1);
            for _ in 0..2 {
                pool.flush(&mut pending(PENDING_FILES)).unwrap();
                assert_eq!(pool.lanes.len(), allowed);
            }
            let mut files = pending(PENDING_FILES);
            reject_sync(&mut files[PENDING_FILES - allowed - 1]);
            assert!(matches!(pool.flush(&mut files), Err(Failure::Io(_))));
        }
    }

    #[test]
    fn cancellation_while_collecting_a_batch_cannot_return_success() {
        let control = Control::default();
        let mut pool = FileSync::new(&control);
        let (submit, tasks) = mpsc::sync_channel::<PendingFile>(1);
        let (results, finished) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let item = tasks.recv().unwrap();
            item.file.sync_all().unwrap();
            control.cancel();
            results.send((item, Ok(()))).unwrap();
        });
        pool.lanes.push(Lane {
            submit,
            finished,
            worker,
        });
        pool.limit = 1;
        let mut files = pending(PENDING_FILES);
        assert!(matches!(pool.flush(&mut files), Err(Failure::Cancelled)));
        assert_eq!(files.len(), PENDING_FILES);
        assert!(pool.lanes.is_empty());
    }

    #[test]
    fn a_missing_reply_fails_closed_and_joins_the_remaining_workers() {
        let mut pool = FileSync::new(&Control::default());
        let (submit, tasks) = mpsc::sync_channel(1);
        let (lost, finished) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            drop(tasks.recv().unwrap());
            drop(lost);
        });
        pool.lanes.push(Lane {
            submit,
            finished,
            worker,
        });
        assert!(matches!(
            pool.flush(&mut pending(PENDING_FILES)),
            Err(Failure::Io(_))
        ));
        assert!(pool.lanes.is_empty());
    }
}
