//! Run a fixed helper with a deadline. Child output goes to an anonymous file,
//! avoiding a pipe deadlock if the consumer has already cancelled its request.
use crate::fs_ops::Control;
use std::{
    io::{self, Read, Seek},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) fn run(
    cmd: &mut Command,
    control: &Control,
    timeout: Duration,
    limit: u64,
) -> io::Result<Vec<u8>> {
    if control.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut output = tempfile::tempfile()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(io::Error::other("系统服务拒绝操作或无法处理该内容"));
                }
                break;
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
        let cancelled = control.is_cancelled();
        if cancelled || start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if cancelled {
                io::ErrorKind::Interrupted
            } else {
                io::ErrorKind::TimedOut
            }
            .into());
        }
        thread::sleep(Duration::from_millis(15));
    }
    output.rewind()?;
    let mut data = Vec::new();
    output.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::other("辅助程序输出过大"));
    }
    Ok(data)
}
