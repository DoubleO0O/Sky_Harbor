use super::{Control, Failure, Outcome, Transfer};
use std::path::PathBuf;

#[derive(Debug)]
pub struct BatchItem {
    pub index: usize,
    pub source: PathBuf,
    pub requested: PathBuf,
    pub outcome: Result<Outcome, Failure>,
}

pub enum BatchUpdate {
    Progress { index: usize, bytes: u64 },
    Finished(Box<BatchItem>),
}

/// Every item, even an unstarted cancelled one, has a terminal result.
/// A failure never authorizes cleanup of any other source.
pub fn execute_batch(tasks: Vec<Transfer>, control: &Control, mut notify: impl FnMut(BatchUpdate)) {
    for (index, task) in tasks.into_iter().enumerate() {
        let outcome = task.run_observed(control, |bytes| {
            notify(BatchUpdate::Progress { index, bytes })
        });
        notify(BatchUpdate::Finished(Box::new(BatchItem {
            index,
            source: task.source,
            requested: task.requested,
            outcome,
        })));
    }
}
