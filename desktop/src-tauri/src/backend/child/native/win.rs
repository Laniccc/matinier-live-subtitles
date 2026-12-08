use std::ffi::c_void;
use std::fs::File;
use std::mem::{replace, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use super::{Error, Result};
use crate::backend::child::{SuspendedChild, activate_suspended, validate_handles};

pub(super) struct Owned(HANDLE);
// Kernel process, job and pipe handles may be moved between owner threads.
unsafe impl Send for Owned {}

impl Owned {
    pub(super) fn handle(&self) -> HANDLE {
        self.0
    }

    fn file(mut self) -> File {
        let handle = replace(&mut self.0, HANDLE::default());
        unsafe { File::from_raw_handle(handle.0) }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn pipe(child_reads: bool, requested: u32) -> Result<(Owned, Owned)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: true.into(),
    };
    let mut read = Owned(HANDLE::default());
    let mut write = Owned(HANDLE::default());
    unsafe { CreatePipe(&mut read.0, &mut write.0, Some(&attributes), requested) }
        .map_err(|_| Error::Launch)?;
    let (parent, child) = if child_reads {
        (write, read)
    } else {
        (read, write)
    };
    unsafe { SetHandleInformation(parent.0, HANDLE_FLAG_INHERIT.0, Default::default()) }
        .map_err(|_| Error::Launch)?;
    Ok((parent, child))
}

struct Attributes {
    storage: Box<[usize]>,
}

impl Attributes {
    fn get(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }

    fn new(handles: &[HANDLE]) -> Result<Self> {
        let mut bytes = 0;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut bytes) };
        if bytes == 0 || bytes > 65536 {
            return Err(Error::Launch);
        }
        let mut storage = vec![0_usize; bytes.div_ceil(size_of::<usize>())].into_boxed_slice();
        unsafe {
            InitializeProcThreadAttributeList(
                Some(LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast())),
                1,
                None,
                &mut bytes,
            )
        }
        .map_err(|_| Error::Launch)?;
        let mut attributes = Self { storage };
        unsafe {
            UpdateProcThreadAttribute(
                attributes.get(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                std::mem::size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(|_| Error::Launch)?;
        Ok(attributes)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.get()) };
    }
}

pub(super) struct Pipes {
    pub(super) input: File,
    pub(super) output: File,
    pub(super) errors: File,
    pub(super) requests: File,
    pub(super) responses: File,
}

pub(super) struct Process {
    pub(super) process: Owned,
    job: Owned,
}

impl Process {
    pub(super) fn terminate(&self) -> Result<()> {
        unsafe { TerminateJobObject(self.job.0, 70) }.map_err(|_| Error::Cleanup)
    }

    pub(super) fn root_exited(&self) -> bool {
        (unsafe { WaitForSingleObject(self.process.0, 0) }) == WAIT_OBJECT_0
    }

    pub(super) fn exited(&self) -> bool {
        if !self.root_exited() {
            return false;
        }
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        unsafe {
            QueryInformationJobObject(
                Some(self.job.0),
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                None,
            )
        }
        .is_ok()
            && accounting.ActiveProcesses == 0
    }
}

struct Suspended {
    process: Process,
    primary: Owned,
    assigned: bool,
}

impl SuspendedChild for Suspended {
    fn assign_to_job(&mut self) -> Result<()> {
        unsafe { AssignProcessToJobObject(self.process.job.0, self.process.process.0) }
            .map_err(|_| Error::Launch)?;
        self.assigned = true;
        Ok(())
    }
    fn resume_child(&mut self) -> Result<()> {
        if unsafe { ResumeThread(self.primary.handle()) } == 1 {
            Ok(())
        } else {
            Err(Error::Launch)
        }
    }
    fn abort_and_confirm(&mut self) -> bool {
        if self.assigned {
            let _ = self.process.terminate();
        } else {
            let _ = unsafe { TerminateProcess(self.process.process.handle(), 71) };
        }
        let _ = unsafe { WaitForSingleObject(self.process.process.handle(), 2000) };
        self.process.root_exited() && (!self.assigned || self.process.exited())
    }
}

fn environment() -> Vec<u16> {
    let mut result = Vec::new();
    // A Unicode block, explicitly provided even if no optional variable exists.
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            if Path::new(&value).is_absolute() {
                result.extend(name.encode_utf16());
                result.push(b'=' as u16);
                result.extend(value.encode_wide());
                result.push(0);
            }
        }
    }
    if result.is_empty() {
        result.push(0);
    }
    result.push(0);
    result
}

pub(super) fn launch(root: &Path) -> Result<(Process, Pipes)> {
    launch_mode(root, None)
}

pub(super) fn launch_history(root: &Path, epoch: [u8; 16]) -> Result<(Process, Pipes)> {
    launch_mode(root, Some(epoch))
}

fn launch_mode(root: &Path, history: Option<[u8; 16]>) -> Result<(Process, Pipes)> {
    if !root.is_absolute() {
        return Err(Error::Launch);
    }
    let executable = root.join("python.exe");
    let path: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
    let directory: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    if path[..path.len() - 1].iter().any(|&c| c == 0 || c == 34)
        || directory[..directory.len() - 1].contains(&0)
    {
        return Err(Error::Launch);
    }

    let (input, cin) = pipe(true, 704)?;
    let (output, cout) = pipe(false, 16384)?;
    let (errors, cerr) = pipe(false, 4096)?;
    let (requests, req) = pipe(false, 44)?;
    let (responses, resp) = pipe(true, 2048)?;
    let handles = [cin.0, cout.0, cerr.0, req.0, resp.0];
    let values = validate_handles(handles.map(|handle| handle.0 as usize))?;
    let mut attributes = Attributes::new(if history.is_some() {
        &handles[..3]
    } else {
        &handles[..]
    })?;

    let mut command = vec![34_u16];
    command.extend_from_slice(&path[..path.len() - 1]);
    command.push(34);
    let (request_handle, response_handle) = if history.is_some() {
        (0, 0)
    } else {
        (values[3], values[4])
    };
    command.extend(
        format!(
            " -I -B -u -m app.desktop {} {}",
            request_handle, response_handle
        )
        .encode_utf16(),
    );
    let folder = unsafe {
        windows::Win32::UI::Shell::SHGetKnownFolderPath(
            &windows::Win32::UI::Shell::FOLDERID_LocalAppData,
            windows::Win32::UI::Shell::KF_FLAG_DEFAULT,
            None,
        )
    }
    .map_err(|_| Error::Launch)?;
    let local = unsafe { folder.to_string() };
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(folder.0.cast())) };
    let database = std::path::PathBuf::from(local.map_err(|_| Error::Launch)?)
        .join("Matinier")
        .join("captions.sqlite3");
    let database = database.to_str().ok_or(Error::Launch)?;
    if database.contains(['"', '\0']) {
        return Err(Error::Launch);
    }
    command.extend(format!(" \"{database}\"").encode_utf16());
    if let Some(epoch) = history {
        let hex = crate::backend::protocol::epoch_hex(epoch);
        command.extend(" --history ".encode_utf16());
        command.extend(hex.into_iter().map(u16::from));
    }
    command.push(0);
    let environment = environment();
    let job = Owned(unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|_| Error::Launch)?);
    let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limit as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| Error::Launch)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = cin.0;
    startup.StartupInfo.hStdOutput = cout.0;
    startup.StartupInfo.hStdError = cerr.0;
    startup.lpAttributeList = attributes.get();
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(path.as_ptr()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            Some(environment.as_ptr().cast::<c_void>()),
            PCWSTR(directory.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    }
    .map_err(|_| Error::Launch)?;
    let mut suspended = Suspended {
        process: Process {
            process: Owned(info.hProcess),
            job,
        },
        primary: Owned(info.hThread),
        assigned: false,
    };
    // The parent never retains child ends, including rollback after assignment.
    drop((cin, cout, cerr, req, resp));
    activate_suspended(&mut suspended)?;
    Ok((
        suspended.process,
        Pipes {
            input: input.file(),
            output: output.file(),
            errors: errors.file(),
            requests: requests.file(),
            responses: responses.file(),
        },
    ))
}
