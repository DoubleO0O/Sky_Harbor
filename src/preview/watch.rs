//! A preview is a snapshot of one entry. Moving any ancestor can detach the
//! name without changing the file at all, even if another hard link remains.
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{
        CWD, Mode, OFlags, ResolveFlags,
        inotify::{self, CreateFlags, WatchFlags as W},
        openat2,
    },
};
use std::{
    fs::File,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    path::Path,
};

/// A single nonblocking event source, with a bounded watch set per viewer.
pub struct Watch {
    fd: OwnedFd,
    complete: bool,
}

impl AsRawFd for Watch {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Watch {
    pub(super) fn new(path: &Path, file: &File) -> Option<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
        // Watch the actual descriptor. An inode swapped in after open must
        // neither receive this watch nor provide the bytes being previewed.
        inotify::add_watch(
            &fd,
            format!("/proc/self/fd/{}", file.as_raw_fd()),
            W::MODIFY | W::ATTRIB | W::MOVE_SELF | W::DELETE_SELF | W::CLOSE_WRITE,
        )
        .ok()?;
        let mut complete = true;
        for (depth, ancestor) in path.ancestors().skip(1).enumerate() {
            if depth >= 64 {
                complete = false;
                break;
            }
            if watch_directory(&fd, ancestor).is_err() {
                // A searchable directory need not be readable. Keep the
                // watches we have and label this as a snapshot in the UI.
                complete = false;
            }
        }
        Some(Self { fd, complete })
    }

    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Never paint a frame already invalidated while it was being decoded
    /// or waiting in the UI queue. Any event or watcher failure is terminal.
    pub fn changed(&self) -> bool {
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        poll(&mut fds, Some(&Default::default())) != Ok(0)
    }
}

fn watch_directory(fd: &OwnedFd, path: &Path) -> rustix::io::Result<()> {
    let directory = openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    // Changes to unrelated siblings must not close the preview.
    inotify::add_watch(
        fd,
        format!("/proc/self/fd/{}", directory.as_raw_fd()),
        W::ONLYDIR | W::MOVE_SELF | W::DELETE_SELF,
    )?;
    Ok(())
}
