use super::{check, owned_handle, wide};
use crate::env;
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::File,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    sync::{Mutex, OnceLock},
};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

pub(crate) struct BrowserJob {
    job: OwnedHandle,
    process: OwnedHandle,
}

impl BrowserJob {
    pub(crate) fn is_running(&self) -> io::Result<bool> {
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 0) })?;
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 4_000) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "browser did not terminate",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

fn jobs() -> &'static Mutex<HashMap<u32, BrowserJob>> {
    static JOBS: OnceLock<Mutex<HashMap<u32, BrowserJob>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct Attributes(Vec<usize>);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 2, 0, &mut bytes)
        })?;
        Ok(Self(buffer))
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    fn set_handles(&mut self, attribute: u32, handles: &[HANDLE]) -> io::Result<()> {
        check(unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                attribute as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null_mut(),
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn inheritable(file: &File) -> io::Result<OwnedHandle> {
    let process = unsafe { GetCurrentProcess() };
    let mut handle = null_mut();
    check(unsafe {
        DuplicateHandle(
            process,
            file.as_raw_handle(),
            process,
            &mut handle,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    owned_handle(handle)
}

fn quote_arg(value: &OsStr, output: &mut Vec<u16>) {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    output.push(QUOTE);
    let mut slashes = 0;
    for unit in value.encode_wide() {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        output.extend(std::iter::repeat_n(
            SLASH,
            if unit == QUOTE {
                slashes * 2 + 1
            } else {
                slashes
            },
        ));
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n(SLASH, slashes * 2));
    output.push(QUOTE);
}

fn browser_environment(native_host: Option<(&Path, &str)>) -> Vec<u16> {
    // Do not leak daemon auth tokens into browser or Native Messaging Host processes.
    let mut env_map = std::collections::BTreeMap::new();
    for key in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "PATH",
        "PATHEXT",
        "COMSPEC",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
        "USERDOMAIN",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Some(value) = env::raw_os(key) {
            env_map.insert(key.to_ascii_uppercase(), value);
        }
    }
    if let Some((db, profile)) = native_host {
        env_map.insert(
            "BROWSEHUB_NATIVE_DB".to_string(),
            db.as_os_str().to_os_string(),
        );
        env_map.insert("BROWSEHUB_NATIVE_PROFILE".to_string(), profile.into());
        if let Some(socket) = env::var("DAEMON_SOCK") {
            env_map.insert("BROWSEHUB_DAEMON_SOCK".to_string(), socket.into());
        }
    }
    let mut result = Vec::new();
    for (key, value) in env_map {
        result.extend(OsStr::new(&key).encode_wide());
        result.push(b'=' as u16);
        result.extend(wide(value));
    }
    if result.is_empty() {
        result.push(0);
    }
    result.push(0);
    result
}

pub fn spawn_browser(
    db: &Path,
    profile: &str,
    browser: &Path,
    args: &[String],
    log: &File,
) -> io::Result<u32> {
    let (pid, job) = launch(
        browser,
        args,
        &browser_environment(Some((db, profile))),
        log,
        &[],
    )?;
    let mut jobs = jobs()
        .lock()
        .map_err(|_| io::Error::other("browser job registry unavailable"))?;
    jobs.retain(|_, entry| entry.is_running().unwrap_or(false));
    jobs.insert(pid, job);
    Ok(pid)
}

#[cfg(feature = "cdp")]
pub(crate) fn launch_with_cdp_pipes(
    browser: &Path,
    mut args: Vec<String>,
    read: &File,
    write: &File,
) -> io::Result<(u32, BrowserJob)> {
    let read = inheritable(read)?;
    let write = inheritable(write)?;
    let handles = [read.as_raw_handle(), write.as_raw_handle()];
    // Chromium reads the two inherited Win32 HANDLE values from this switch.
    args.push(format!(
        "--remote-debugging-io-pipes={},{}",
        handles[0] as usize as u32, handles[1] as usize as u32
    ));
    let output = File::options().write(true).open("NUL")?;
    launch(
        browser,
        &args,
        &browser_environment(None),
        &output,
        &handles,
    )
}

fn launch(
    browser: &Path,
    args: &[String],
    environment: &[u16],
    log: &File,
    extra_handles: &[HANDLE],
) -> io::Result<(u32, BrowserJob)> {
    let job = owned_handle(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;

    let stdin = inheritable(&File::open("NUL")?)?;
    let output = inheritable(log)?;
    let job_list = [job.as_raw_handle()];
    let mut inherited_handles = vec![stdin.as_raw_handle(), output.as_raw_handle()];
    inherited_handles.extend_from_slice(extra_handles);
    let mut attributes = Attributes::new()?;
    attributes.set_handles(PROC_THREAD_ATTRIBUTE_JOB_LIST, &job_list)?;
    attributes.set_handles(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited_handles)?;
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = stdin.as_raw_handle();
    info.StartupInfo.hStdOutput = output.as_raw_handle();
    info.StartupInfo.hStdError = output.as_raw_handle();
    info.lpAttributeList = attributes.raw();

    let mut command = Vec::new();
    quote_arg(browser.as_os_str(), &mut command);
    for arg in args {
        command.push(b' ' as u16);
        quote_arg(OsStr::new(arg), &mut command);
    }
    command.push(0);
    let mut process = PROCESS_INFORMATION::default();
    check(unsafe {
        CreateProcessW(
            wide(browser).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            null(),
            &info.StartupInfo,
            &mut process,
        )
    })?;
    let _thread = owned_handle(process.hThread)?;
    let handle = owned_handle(process.hProcess)?;
    Ok((
        process.dwProcessId,
        BrowserJob {
            job,
            process: handle,
        },
    ))
}

pub fn stop_browser(pid: u32) -> io::Result<()> {
    let mut jobs = jobs()
        .lock()
        .map_err(|_| io::Error::other("browser job registry unavailable"))?;
    let entry = jobs
        .get(&pid)
        .ok_or_else(|| io::Error::other("browser process does not belong to this daemon"))?;
    entry.terminate()?;
    jobs.remove(&pid);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE},
    };

    fn fixture_args() -> Vec<String> {
        let (_, module) = module_path!().split_once("::").unwrap();
        vec![
            "--ignored".into(),
            "--exact".into(),
            format!("{module}::browser_child_fixture"),
        ]
    }

    #[test]
    #[ignore = "entry point for the browser process tree fixture"]
    fn browser_child_fixture() {
        if env::raw_os("BROWSEHUB_WINDOWS_TEST_GRANDCHILD").is_none() {
            let Some(db) = env::var("NATIVE_DB") else {
                return;
            };
            let mut child = Command::new(env::current_exe().unwrap())
                .args(fixture_args())
                .env("BROWSEHUB_WINDOWS_TEST_GRANDCHILD", "1")
                .spawn()
                .unwrap();
            fs::write(
                PathBuf::from(db).with_extension("child-pid"),
                child.id().to_string(),
            )
            .unwrap();
            child.wait().unwrap();
        } else {
            thread::sleep(Duration::from_secs(20));
        }
    }

    #[test]
    fn closing_browser_job_terminates_the_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("worker with spaces.sqlite");
        let marker = db.with_extension("child-pid");
        let log = File::create(dir.path().join("browser.log")).unwrap();
        let pid = spawn_browser(
            &db,
            "fixture",
            &env::current_exe().unwrap(),
            &fixture_args(),
            &log,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let child = loop {
            if let Some(pid) = fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.parse().ok())
            {
                break Some(pid);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let job = jobs().lock().unwrap().remove(&pid).unwrap();
        let child = child.expect("browser fixture did not report its child's PID");
        let child_handle =
            owned_handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, child) }).unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(child_handle.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        let BrowserJob { job, process } = job;
        drop(job);
        assert_eq!(
            unsafe { WaitForSingleObject(process.as_raw_handle(), 4_000) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(child_handle.as_raw_handle(), 4_000) },
            WAIT_OBJECT_0
        );
    }
}
