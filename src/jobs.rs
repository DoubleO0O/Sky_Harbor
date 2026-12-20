//! A serial queue of independent file decisions. No GTK state reaches a worker.
use crate::{
    catalog::{Catalog, Relocation},
    fs_ops::{
        self, Collision, Control, DirectoryId, Failure, Operation, Outcome, Receipt, Stamp,
        Transfer,
        trash::{Entry, Trash},
    },
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub enum Job {
    Create {
        folder: PathBuf,
        id: DirectoryId,
        name: OsString,
        directory: bool,
    },
    Transfer {
        task: Transfer,
        copy_labels: bool,
    },
    Trash {
        source: PathBuf,
        parent: DirectoryId,
        stamp: Stamp,
    },
    Restore(Entry),
}
impl Job {
    /// The submitted path, even when the job never reached a worker.
    pub fn origin(&self) -> PathBuf {
        match self {
            Self::Create { folder, name, .. } => folder.join(name),
            Self::Transfer { task, .. } => task.source.clone(),
            Self::Trash { source, .. } => source.clone(),
            Self::Restore(entry) => entry.payload.clone(),
        }
    }
    /// The requested destination. Conflict resolution can choose another name.
    pub fn target(&self) -> Option<&Path> {
        match self {
            Self::Transfer { task, .. } => Some(&task.requested),
            Self::Restore(entry) => Some(&entry.original),
            _ => None,
        }
    }
    fn plan(&self, catalog: &Catalog, origin: &Path) -> Option<Relocation> {
        let plan = match self {
            Self::Create { .. } => return None,
            Self::Transfer {
                task,
                copy_labels: false,
            } if task.operation == Operation::Copy => return None,
            _ => catalog.plan(origin),
        };
        (!plan.is_empty()).then_some(plan)
    }
    fn perform(
        &self,
        trash: &Trash,
        policy: Collision,
        cancel: &Control,
        progress: impl FnMut(u64),
    ) -> Result<Outcome, Failure> {
        cancel.check()?;
        let simple = |path, published, published_in, source_removed| {
            Ok(Outcome::Done(Box::new(Receipt {
                path,
                published,
                published_in,
                bytes: 0,
                source_removed,
                backup: None,
                digest: None,
                generations: None,
            })))
        };
        match self {
            Self::Create {
                folder,
                id,
                name,
                directory,
            } => {
                let (path, stamp) = fs_ops::create_observed(folder, *id, name, *directory)?;
                simple(path, stamp, *id, false)
            }
            Self::Transfer { task, .. } => task.clone().with(policy).run_observed(cancel, progress),
            Self::Trash {
                source,
                parent,
                stamp,
            } => {
                let entry = trash.put_from(source, *stamp, *parent)?;
                let payload = entry.payload_id();
                simple(entry.payload, payload.stamp, payload.parent, true)
            }
            Self::Restore(entry) => trash.restore(entry, policy, cancel),
        }
    }
}

#[derive(Debug)]
pub struct Conflict {
    pub source: PathBuf,
    pub requested: PathBuf,
    pub existing: Stamp,
    pub incoming: Stamp,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Skip,
    KeepBoth,
    Replace,
    Cancel,
}

#[derive(Debug)]
pub struct Record {
    pub source: PathBuf,
    pub result: Result<Outcome, Failure>,
    pub label_warning: bool,
    pub trashed: bool,
}
#[derive(Debug, Default)]
pub struct Report {
    pub records: Vec<Record>,
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub warnings: usize,
    pub catalog: Option<Catalog>,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub current: usize,
    pub total: usize,
    pub staged: u64,
}

/// Always retain a terminal result for each requested item. Skip means skip
/// even if the collision disappears while the person is reading the prompt.
pub fn run(
    jobs: Vec<Job>,
    trash: &Trash,
    catalog_file: &Path,
    cancel: &Control,
    progress: impl FnMut(Progress),
    resolve: impl FnMut(Conflict) -> Decision,
) -> Report {
    run_batch(&jobs, trash, catalog_file, cancel, progress, resolve)
}

/// A caller that needs to report interrupted jobs can keep the immutable
/// requests until it receives the final report, without cloning every path.
pub fn run_batch(
    jobs: &[Job],
    trash: &Trash,
    catalog_file: &Path,
    cancel: &Control,
    mut progress: impl FnMut(Progress),
    mut resolve: impl FnMut(Conflict) -> Decision,
) -> Report {
    let mut report = Report::default();
    let total = jobs.len();
    let mut catalog = Catalog::load(catalog_file).ok();
    let mut sent = Instant::now();
    for (index, job) in jobs.iter().enumerate() {
        let source = job.origin();
        let mut policy = Collision::Ask;
        let mut update = |staged| {
            if sent.elapsed() >= Duration::from_millis(50) || (staged == 0 && index == 0) {
                progress(Progress {
                    current: index + 1,
                    total,
                    staged,
                });
                sent = Instant::now();
            }
        };
        update(0);
        let plan = if cancel.is_cancelled() {
            None
        } else {
            catalog.as_ref().and_then(|c| job.plan(c, &source))
        };
        let mut result = loop {
            let outcome = job.perform(trash, policy, cancel, &mut update);
            let (Err(Failure::Conflict(existing)), Some(requested)) = (&outcome, job.target())
            else {
                break outcome;
            };
            if policy != Collision::Ask {
                break outcome;
            }
            let Ok(incoming) = Stamp::read(&source) else {
                break Err(Failure::Changed);
            };
            match resolve(Conflict {
                source: source.clone(),
                requested: requested.to_owned(),
                existing: *existing,
                incoming,
            }) {
                Decision::Cancel => {
                    cancel.cancel();
                    break Err(Failure::Cancelled);
                }
                Decision::Skip => break Ok(Outcome::Skipped),
                Decision::KeepBoth => policy = Collision::KeepBoth,
                Decision::Replace => policy = Collision::Replace(*existing),
            }
        };
        let mut label_warning = false;
        match &mut result {
            Ok(Outcome::Done(receipt)) => {
                report.completed += 1;
                if let Some(plan) = &plan {
                    match Catalog::change(catalog_file, |current| {
                        current.published(plan, receipt, true)
                    }) {
                        Ok((next, _)) => {
                            catalog = Some(next);
                            report.catalog = catalog.clone();
                        }
                        Err(_) => label_warning = true,
                    }
                } else if catalog.is_none()
                    && (receipt.source_removed
                        || matches!(
                            job,
                            Job::Transfer {
                                copy_labels: true,
                                ..
                            }
                        ))
                {
                    label_warning = true;
                }
                if label_warning {
                    report.warnings += 1;
                }
                receipt.generations = None;
            }
            Ok(Outcome::Skipped) => report.skipped += 1,
            Err(Failure::Cancelled) => report.cancelled += 1,
            Err(_) => report.failed += 1,
        }
        report.records.push(Record {
            source,
            result,
            label_warning,
            trashed: matches!(job, Job::Trash { .. }),
        });
    }
    report
}
