use super::{CdpPipeConfig, build_chromium_args};
use anyhow::{Context, Result};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

pub(super) struct Process(Child);

impl Process {
    pub(super) fn id(&self) -> u32 {
        self.0.id()
    }

    pub(super) fn is_running(&mut self) -> std::io::Result<bool> {
        self.0.try_wait().map(|status| status.is_none())
    }

    pub(super) fn request_exit(&self) {
        // SAFETY: setsid() ran before exec(), so the group belongs to this shard.
        unsafe { libc::kill(-(self.id() as libc::pid_t), libc::SIGTERM) };
    }

    pub(super) fn terminate_and_wait(&mut self) {
        // SAFETY: setsid() ran before exec(), so the group belongs to this shard.
        unsafe { libc::kill(-(self.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

pub(super) fn spawn(config: CdpPipeConfig) -> Result<(File, File, Process)> {
    let (c2b_read, c2b_write) = create_pipe()?;
    let (b2c_read, b2c_write) = create_pipe()?;

    let c2b_read_raw = c2b_read.as_raw_fd();
    let c2b_write_raw = c2b_write.as_raw_fd();
    let b2c_read_raw = b2c_read.as_raw_fd();
    let b2c_write_raw = b2c_write.as_raw_fd();

    let args = build_chromium_args(&config);
    let mut cmd = Command::new(&config.binary);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: The closure runs between fork() and exec() and only invokes async-signal-safe syscalls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }

            let mut read_end = c2b_read_raw;
            let mut write_end = b2c_write_raw;

            if write_end == 3 {
                let relocated = libc::fcntl(write_end, libc::F_DUPFD_CLOEXEC, 5);
                if relocated == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_end);
                write_end = relocated;
            }
            if read_end == 4 {
                let relocated = libc::fcntl(read_end, libc::F_DUPFD_CLOEXEC, 5);
                if relocated == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(read_end);
                read_end = relocated;
            }

            if read_end != 3 {
                if libc::dup2(read_end, 3) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(read_end);
            }

            if write_end != 4 {
                if libc::dup2(write_end, 4) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_end);
            }

            if libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(4, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }

            if c2b_write_raw != 3 && c2b_write_raw != 4 {
                libc::close(c2b_write_raw);
            }
            if b2c_read_raw != 3 && b2c_read_raw != 4 {
                libc::close(b2c_read_raw);
            }

            Ok(())
        });
    }

    let child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn Chromium binary '{}' with --remote-debugging-pipe",
            config.binary.display()
        )
    })?;

    drop(c2b_read);
    drop(b2c_write);

    let writer = File::from(c2b_write);
    let reader = File::from(b2c_read);

    Ok((writer, reader, Process(child)))
}

pub(super) fn create_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];

    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };

    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };

    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create unix pipe");
    }

    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    #[cfg(not(target_os = "linux"))]
    {
        set_cloexec(read_fd.as_raw_fd())?;
        set_cloexec(write_fd.as_raw_fd())?;
    }

    Ok((read_fd, write_fd))
}

#[cfg(test)]
pub(super) fn spawn_pipe_fixture(mode: &str) -> Result<(File, File, Process, File)> {
    let (c2b_read, c2b_write) = create_pipe()?;
    let (b2c_read, b2c_write) = create_pipe()?;
    let held_write = File::from(b2c_write.try_clone().context("clone b2c_write")?);

    let c2b_read_raw = c2b_read.as_raw_fd();
    let b2c_write_raw = b2c_write.as_raw_fd();
    let c2b_write_raw = c2b_write.as_raw_fd();
    let b2c_read_raw = b2c_read.as_raw_fd();

    let exe = crate::env::current_exe().context("resolve current_exe")?;
    let mode_arg = format!("--fixture-mode={mode}");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--ignored",
        "--exact",
        "driver::cdp_pipe::tests::cdp_pipe_exit_fixture",
        "--",
        &mode_arg,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    // SAFETY: only async-signal-safe syscalls between fork() and exec().
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            let mut read_end = c2b_read_raw;
            let mut write_end = b2c_write_raw;
            if write_end == 3 {
                let relocated = libc::fcntl(write_end, libc::F_DUPFD_CLOEXEC, 5);
                if relocated == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_end);
                write_end = relocated;
            }
            if read_end == 4 {
                let relocated = libc::fcntl(read_end, libc::F_DUPFD_CLOEXEC, 5);
                if relocated == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(read_end);
                read_end = relocated;
            }
            if read_end != 3 {
                if libc::dup2(read_end, 3) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(read_end);
            }
            if write_end != 4 {
                if libc::dup2(write_end, 4) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_end);
            }
            if libc::fcntl(3, libc::F_SETFD, 0) == -1 || libc::fcntl(4, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if c2b_write_raw != 3 && c2b_write_raw != 4 {
                libc::close(c2b_write_raw);
            }
            if b2c_read_raw != 3 && b2c_read_raw != 4 {
                libc::close(b2c_read_raw);
            }
            Ok(())
        });
    }

    let child = cmd.spawn().context("spawn cdp pipe exit fixture")?;
    drop(c2b_read);
    drop(b2c_write);

    Ok((
        File::from(c2b_write),
        File::from(b2c_read),
        Process(child),
        held_write,
    ))
}

#[cfg(test)]
pub(super) fn open_fixture_pipes() -> Option<(File, File)> {
    // SAFETY: fixture child owns inherited fds 3 (read) and 4 (write).
    let input = unsafe { File::from_raw_fd(3) };
    let output = unsafe { File::from_raw_fd(4) };
    Some((input, output))
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: libc::c_int) -> Result<()> {
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if rc == -1 {
        return Err(std::io::Error::last_os_error()).context("failed to set FD_CLOEXEC");
    }
    Ok(())
}
