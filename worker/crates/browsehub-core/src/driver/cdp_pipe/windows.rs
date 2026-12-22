use super::{CdpPipeConfig, build_chromium_args};
use crate::os::windows::jobs::{BrowserJob, launch_with_cdp_pipes};
use anyhow::{Context, Result};
use std::fs::File;
use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::System::Pipes::CreatePipe;

pub(super) struct Process {
    id: u32,
    job: BrowserJob,
}

impl Process {
    pub(super) fn id(&self) -> u32 {
        self.id
    }

    pub(super) fn is_running(&mut self) -> io::Result<bool> {
        self.job.is_running()
    }

    pub(super) fn request_exit(&self) {
        // Closing the writer sends EOF to Chromium before the Job Object is terminated.
    }

    pub(super) fn terminate_and_wait(&mut self) {
        let _ = self.job.terminate();
    }
}

pub(super) fn spawn(config: CdpPipeConfig) -> Result<(File, File, Process)> {
    let (child_read, writer) = create_pipe()?;
    let (reader, child_write) = create_pipe()?;
    let (id, job) = launch_with_cdp_pipes(
        &config.binary,
        build_chromium_args(&config),
        &File::from(child_read),
        &File::from(child_write),
    )
    .with_context(|| {
        format!(
            "failed to spawn Chromium with CDP pipes at '{}'",
            config.binary.display()
        )
    })?;
    Ok((File::from(writer), File::from(reader), Process { id, job }))
}

pub(super) fn create_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
        return Err(io::Error::last_os_error()).context("failed to create Windows pipe");
    }
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

#[cfg(test)]
pub(super) fn spawn_pipe_fixture(mode: &str) -> Result<(File, File, Process, File)> {
    let (child_read, writer) = create_pipe()?;
    let (reader, child_write) = create_pipe()?;
    let child_write_file = File::from(child_write);
    let held_write = child_write_file.try_clone().context("clone child_write")?;
    let exe = crate::env::current_exe().context("resolve current_exe")?;
    let (id, job) = launch_with_cdp_pipes(
        &exe,
        vec![
            "--ignored".into(),
            "--exact".into(),
            "driver::cdp_pipe::tests::cdp_pipe_exit_fixture".into(),
            "--".into(),
            format!("--fixture-mode={mode}"),
        ],
        &File::from(child_read),
        &child_write_file,
    )?;
    Ok((
        File::from(writer),
        File::from(reader),
        Process { id, job },
        held_write,
    ))
}

#[cfg(test)]
pub(super) fn open_fixture_pipes() -> Option<(File, File)> {
    let handles = crate::env::args().find_map(|arg| {
        arg.strip_prefix("--remote-debugging-io-pipes=")
            .map(str::to_owned)
    })?;
    let (input, output) = handles.split_once(',')?;
    let raw_handle = |value: &str| value.parse::<u32>().ok().map(|v| v as usize as _);
    let input = unsafe { File::from_raw_handle(raw_handle(input)?) };
    let output = unsafe { File::from_raw_handle(raw_handle(output)?) };
    Some((input, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::cdp_pipe::CdpPipeClient;
    use crate::env;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        time::Duration,
    };

    #[test]
    #[ignore = "entry point for the inherited CDP pipe fixture"]
    fn browser_fixture() {
        let Some(handles) = env::args().find_map(|arg| {
            arg.strip_prefix("--remote-debugging-io-pipes=")
                .map(str::to_owned)
        }) else {
            return;
        };
        let (input, output) = handles.split_once(',').unwrap();
        let raw_handle = |value: &str| value.parse::<u32>().unwrap() as usize as _;
        let input = unsafe { File::from_raw_handle(raw_handle(input)) };
        let mut output = unsafe { File::from_raw_handle(raw_handle(output)) };
        let mut reader = BufReader::new(input);
        let mut frame = Vec::new();
        reader.read_until(0, &mut frame).unwrap();
        assert_eq!(frame.pop(), Some(0));
        let request: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(request["method"], "Browser.getVersion");
        serde_json::to_writer(
            &mut output,
            &json!({"id": request["id"], "result": {"product": "fixture"}}),
        )
        .unwrap();
        output.write_all(&[0]).unwrap();
        frame.clear();
        assert_eq!(reader.read_until(0, &mut frame).unwrap(), 0);
    }

    #[tokio::test]
    async fn uses_inherited_handles_in_child_and_closes_pipe_on_shutdown() {
        let (_, module) = module_path!().split_once("::").unwrap();
        let (child_read, writer) = create_pipe().unwrap();
        let (reader, child_write) = create_pipe().unwrap();
        let (id, job) = launch_with_cdp_pipes(
            &env::current_exe().unwrap(),
            vec![
                "--ignored".into(),
                "--exact".into(),
                format!("{module}::browser_fixture"),
                "--".into(),
            ],
            &File::from(child_read),
            &File::from(child_write),
        )
        .unwrap();
        let client = CdpPipeClient::from_parts(
            File::from(writer),
            File::from(reader),
            Some(Process { id, job }),
            id,
        );
        let result = client
            .send_with_timeout(
                "Browser.getVersion",
                json!({}),
                None,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(result["product"], "fixture");
        client.shutdown().await;
        assert!(!client.is_alive());
    }
}
