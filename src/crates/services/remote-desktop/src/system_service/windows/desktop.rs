//! Remote desktop host started as LocalSystem inside the caller's session.
//!
//! A user-level process cannot capture or control administrator windows, UAC
//! prompts and the lock screen. The service therefore starts the desktop host
//! itself, as an installed RustDesk does. The host hands files, the clipboard
//! and terminals back to a process running with the signed-in user's token.
//!
//! Only the copy in the protected service directory is ever started, only for
//! accounts approved there, and only in the session the caller is logged in to.

use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::io::{split, AsyncReadExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use tokio::sync::Notify;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, HLOCAL,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, RevertToSelf, TokenSessionId, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Pipes::{CreatePipe, ImpersonateNamedPipeClient};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess, GetCurrentThread,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken, OpenThreadToken,
    ResumeThread, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW,
};

use super::super::{access, relay, ServiceRequest, ServiceResponse};
use super::{installed_service_dir, ping_service, system_token_for_session};
use crate::binaries::{packaged_rustdesk_binary, rustdesk_binary_name, sidecar_files};

/// One host per Link slot, with room for hosts that are still shutting down.
const MAX_HOSTS: usize = 8;

static NEXT_HOST: AtomicU64 = AtomicU64::new(1);
static HOSTS: Mutex<Vec<RunningHost>> = Mutex::new(Vec::new());
/// Handles are briefly inheritable while a child is created. No other child
/// may be created in that window, or it would keep the pipe open.
pub(super) static INHERITED_HANDLES: Mutex<()> = Mutex::new(());

struct RunningHost {
    id: u64,
    sid: String,
    stop: Arc<Notify>,
}

/// Keeps a host in the list that revocation consults.
struct HostSlot {
    id: u64,
    stop: Arc<Notify>,
}

impl HostSlot {
    fn reserve(sid: &str) -> Option<Self> {
        let mut hosts = HOSTS.lock().unwrap_or_else(|e| e.into_inner());
        if hosts.len() >= MAX_HOSTS {
            return None;
        }
        let id = NEXT_HOST.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(Notify::new());
        hosts.push(RunningHost {
            id,
            sid: sid.to_owned(),
            stop: Arc::clone(&stop),
        });
        Some(Self { id, stop })
    }
}

impl Drop for HostSlot {
    fn drop(&mut self) {
        HOSTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|host| host.id != self.id);
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: called only with a handle this module just received ownership of.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn token_sid(token: &OwnedHandle) -> Option<String> {
    // SAFETY: the usize buffer is aligned for TOKEN_USER and outlives the SID
    // pointer inside it. LocalFree owns the returned string.
    unsafe {
        let mut bytes = 0;
        let _ = GetTokenInformation(raw(token), TokenUser, None, 0, &mut bytes);
        if bytes == 0 {
            return None;
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            raw(token),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )
        .ok()?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).ok()?;
        let sid = text.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        sid
    }
}

fn token_session(token: &OwnedHandle) -> Option<u32> {
    let (mut session, mut bytes) = (0u32, 0);
    // SAFETY: the output is exactly the DWORD this query returns.
    unsafe {
        GetTokenInformation(
            raw(token),
            TokenSessionId,
            Some(std::ptr::from_mut(&mut session).cast()),
            size_of::<u32>() as u32,
            &mut bytes,
        )
        .ok()?;
    }
    Some(session)
}

/// Account of this process, named in the installer's approval.
pub(super) fn current_user_sid() -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: the current-process pseudo handle needs no release.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()? };
    token_sid(&owned(token))
}

pub(super) struct Caller {
    sid: String,
    session: u32,
}

impl Caller {
    /// Read the identity the kernel recorded for this connection. A process ID
    /// could already belong to somebody else. Requires a request to have been
    /// read from the pipe.
    pub(super) fn of(pipe: HANDLE) -> Option<Self> {
        // SAFETY: the pipe outlives this synchronous call, and the thread never
        // leaves the block while it still impersonates the caller.
        let token = unsafe {
            ImpersonateNamedPipeClient(pipe).ok()?;
            let mut token = HANDLE::default();
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
            if RevertToSelf().is_err() {
                // Continuing would run service code with a caller's identity.
                std::process::abort();
            }
            opened.ok()?;
            owned(token)
        };
        Some(Self {
            sid: token_sid(&token)?,
            session: token_session(&token)?,
        })
    }

    pub(super) fn is_authorized(&self) -> bool {
        access::is_authorized(&installed_service_dir(), &self.sid)
    }

    /// A process of the same account in the services session, or one started
    /// inside somebody else's session, has no desktop of its own.
    fn owns_session(&self) -> bool {
        if self.session == 0 {
            return false;
        }
        let mut token = HANDLE::default();
        // SAFETY: on success the token is owned and closed by `owned`.
        unsafe { WTSQueryUserToken(self.session, &mut token) }.is_ok()
            && token_sid(&owned(token)).as_deref() == Some(self.sid.as_str())
    }
}

pub(super) fn installed_host() -> PathBuf {
    installed_service_dir().join(rustdesk_binary_name())
}

struct HostChild {
    process: OwnedHandle,
    /// Closing the only handle ends the host and everything it started.
    job: OwnedHandle,
    stdin: File,
    stdout: File,
    stderr: File,
}

/// Ends the host with its job and reports how it went.
async fn finish(process: OwnedHandle, job: OwnedHandle) -> Option<u32> {
    drop(job);
    tokio::task::spawn_blocking(move || {
        let mut code = 0;
        // SAFETY: the closure owns the process handle for both calls.
        let ended = unsafe {
            WaitForSingleObject(raw(&process), 2_000) == WAIT_OBJECT_0
                && GetExitCodeProcess(raw(&process), &mut code).is_ok()
        };
        ended.then_some(code)
    })
    .await
    .ok()
    .flatten()
}

fn pipe(child_reads: bool) -> windows::core::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both returned handles are owned right below.
    unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0)? };
    let (read, write) = (owned(read), owned(write));
    let (ours, theirs) = if child_reads {
        (write, read)
    } else {
        (read, write)
    };
    // SAFETY: `ours` is an open handle of this process.
    unsafe { SetHandleInformation(raw(&ours), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))? };
    Ok((ours, theirs))
}

fn kill_on_close_job() -> windows::core::Result<OwnedHandle> {
    // SAFETY: the new handle is owned immediately.
    let job = owned(unsafe { CreateJobObjectW(None, PCWSTR::null())? });
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and length describe the structure of this class.
    unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )?;
    }
    Ok(job)
}

fn spawn_host(session: u32) -> Result<HostChild, String> {
    let executable = installed_host();
    let token = owned(system_token_for_session(session)?);
    start_host(&executable, &token)
        .map_err(|error| format!("rustdesk_spawn_failed: {error} ({})", executable.display()))
}

fn start_host(executable: &Path, token: &OwnedHandle) -> windows::core::Result<HostChild> {
    let job = kill_on_close_job()?;
    let _inherit = INHERITED_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let (stdin, child_stdin) = pipe(true)?;
    let (stdout, child_stdout) = pipe(false)?;
    let (stderr, child_stderr) = pipe(false)?;
    let inherited = [raw(&child_stdin), raw(&child_stdout), raw(&child_stderr)];

    let application = HSTRING::from(executable.as_os_str());
    let directory = HSTRING::from(executable.parent().unwrap_or(executable).as_os_str());
    let mut command: Vec<u16> = format!("\"{}\" --host\0", executable.display())
        .encode_utf16()
        .collect();
    let mut desktop: Vec<u16> = "WinSta0\\Default\0".encode_utf16().collect();

    // SAFETY: every buffer referenced by the startup information, including
    // the attribute list and the handles it names, lives until the call ends.
    let process = unsafe {
        let mut bytes = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let attributes = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(attributes), 1, None, &mut bytes)?;
        let mut process = PROCESS_INFORMATION::default();
        let created = UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherited.as_ptr().cast()),
            size_of_val(&inherited),
            None,
            None,
        )
        .and_then(|()| {
            let startup = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW {
                    cb: size_of::<STARTUPINFOEXW>() as u32,
                    lpDesktop: PWSTR(desktop.as_mut_ptr()),
                    dwFlags: STARTF_USESTDHANDLES,
                    hStdInput: inherited[0],
                    hStdOutput: inherited[1],
                    hStdError: inherited[2],
                    ..Default::default()
                },
                lpAttributeList: attributes,
            };
            CreateProcessAsUserW(
                Some(raw(token)),
                PCWSTR(application.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR(directory.as_ptr()),
                &startup.StartupInfo,
                &mut process,
            )
        });
        DeleteProcThreadAttributeList(attributes);
        created?;
        process
    };
    let (process, thread) = (owned(process.hProcess), owned(process.hThread));
    // SAFETY: all three handles stay open for these calls.
    unsafe {
        // The host runs only once it can no longer outlive this service.
        if let Err(error) = AssignProcessToJobObject(raw(&job), raw(&process)) {
            let _ = TerminateProcess(raw(&process), 1);
            return Err(error);
        }
        if ResumeThread(raw(&thread)) == u32::MAX {
            return Err(windows::core::Error::from_win32());
        }
    }
    Ok(HostChild {
        process,
        job,
        stdin: File::from(stdin),
        stdout: File::from(stdout),
        stderr: File::from(stderr),
    })
}

fn refusal(error: &str) -> ServiceResponse {
    ServiceResponse {
        ok: false,
        error: Some(error.to_owned()),
        as_system: true,
        ..Default::default()
    }
}

fn admit(caller: Option<Caller>) -> Result<(HostSlot, HostChild), String> {
    let caller = caller.ok_or("desktop_not_authorized")?;
    if !caller.owns_session() {
        return Err("desktop_session_unavailable".into());
    }
    // Listed before the approval is read, so a revocation that comes later
    // always finds this host.
    let slot = HostSlot::reserve(&caller.sid).ok_or("remote_desktop_busy")?;
    if !caller.is_authorized() {
        return Err("desktop_not_authorized".into());
    }
    let child = spawn_host(caller.session)?;
    Ok((slot, child))
}

/// Service side of one `HostDesktop` connection.
pub(super) async fn serve(connection: BufReader<NamedPipeServer>, caller: Option<Caller>) {
    let (requests, mut client) = split(connection);
    let session = caller.as_ref().map(|caller| caller.session);
    let admitted = admit(caller);
    let response = match &admitted {
        Ok(_) => ServiceResponse {
            ok: true,
            as_system: true,
            pid: Some(std::process::id()),
            ..Default::default()
        },
        Err(error) => refusal(error),
    };
    let Ok(reply) = serde_json::to_string(&response) else {
        return;
    };
    let sent = relay::send_line(&mut client, &reply).await.is_ok();
    let mut requests = BufReader::new(requests);
    if let (true, Ok((slot, child))) = (sent, admitted) {
        let host = relay::HostStreams {
            stdin: tokio::fs::File::from_std(child.stdin),
            stdout: tokio::fs::File::from_std(child.stdout),
            stderr: tokio::fs::File::from_std(child.stderr),
        };
        let secure_attention = || {
            // The request always reaches the console, whoever is signed in there.
            if session == Some(crate::unlock::windows::active_console()) {
                tokio::task::spawn_blocking(super::invoke_send_sas_as_system);
            }
        };
        relay::run(
            &mut requests,
            &mut client,
            host,
            slot.stop.notified(),
            secure_attention,
        )
        .await;
        let code = finish(child.process, child.job).await;
        let _ = relay::send_line(&mut client, &relay::exit_event(code)).await;
    }
    // The last line is lost if the pipe closes before the caller has read it.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while requests.read(&mut [0; 64]).await.is_ok_and(|n| n > 0) {}
    })
    .await;
}

/// Service side of `RevokeDesktop`: an account only ever removes itself.
pub(super) fn revoke_caller(caller: Option<Caller>) -> ServiceResponse {
    let Some(caller) = caller else {
        return refusal("desktop_not_authorized");
    };
    let removed = access::revoke(&installed_service_dir(), &caller.sid);
    for host in HOSTS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if host.sid == caller.sid {
            host.stop.notify_one();
        }
    }
    match removed {
        Ok(()) => ServiceResponse {
            ok: true,
            as_system: true,
            ..Default::default()
        },
        Err(error) => refusal(&format!("desktop_revoke_failed: {error}")),
    }
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

const SETUP_REQUIRED: &str = "unlock_windows_setup_required";

/// Starts a LocalSystem desktop host in this session. The returned connection
/// carries its JSON lines and must stay open for as long as it should run.
pub(crate) async fn open(
    allowed: &(dyn Fn() -> bool + Sync),
) -> Result<BufReader<NamedPipeClient>, String> {
    let helper = ping_service()
        .await
        .map_err(|error| format!("{SETUP_REQUIRED}: {error}"))?;
    if !helper.supports_desktop() {
        return Err(SETUP_REQUIRED.into());
    }
    let (response, connection) = super::exchange(
        &ServiceRequest::HostDesktop,
        Duration::from_secs(10),
        helper.pid,
        allowed,
    )
    .await
    .map_err(|error| super::super::service_error("rustdesk_spawn_failed", error))?;
    if response.ok {
        return Ok(connection);
    }
    let error = response.error.unwrap_or_default();
    Err(match error.as_str() {
        "desktop_not_authorized" => SETUP_REQUIRED.into(),
        "desktop_session_unavailable" => {
            "unlock_not_confirmed: interactive session unavailable".into()
        }
        "" => "rustdesk_spawn_failed".into(),
        _ => error,
    })
}

/// Withdraws this account's approval. Without a running service there is no
/// host to end, and only an administrator could change the list.
pub(crate) async fn revoke() -> Result<(), String> {
    if !super::is_running() {
        return Ok(());
    }
    let helper = ping_service().await?;
    if !helper.desktop_host && !helper.desktop_authorized {
        return Ok(());
    }
    let (response, _) = super::exchange(
        &ServiceRequest::RevokeDesktop,
        Duration::from_secs(5),
        helper.pid,
        &|| true,
    )
    .await?;
    if response.ok {
        Ok(())
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "desktop_revoke_failed".into()))
    }
}

type FileStamp = (u64, Option<SystemTime>);

/// The protected copy is only replaced with an administrator's consent, so it
/// can be older than the one shipped with this version of the application.
pub(crate) fn host_outdated() -> bool {
    static LAST: Mutex<Option<(FileStamp, FileStamp, bool)>> = Mutex::new(None);
    let stamp = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.len(), meta.modified().ok()))
    };
    let Some(packaged) = packaged_rustdesk_binary() else {
        return false;
    };
    let installed = installed_host();
    let (Some(new), Some(old)) = (stamp(&packaged.executable), stamp(&installed)) else {
        return false;
    };
    if new.0 != old.0 {
        return true;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((a, b, outdated)) = *last {
        if a == new && b == old {
            return outdated;
        }
    }
    let Ok(same) = same_contents(&packaged.executable, &installed) else {
        return false;
    };
    *last = Some((new, old, !same));
    !same
}

fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    let (mut left, mut right) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let count = a.read(&mut left)?;
        if count == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        if b.read_exact(&mut right[..count]).is_err() || left[..count] != right[..count] {
            return Ok(false);
        }
    }
}

/// Installer: replace the protected host with the one packaged next to it.
pub(super) fn install_host(directory: &Path) -> Result<(), String> {
    let packaged = packaged_rustdesk_binary()
        .ok_or("openbitfun-rustdesk.exe was not found next to OpenBitFun; reinstall OpenBitFun")?;
    for file in sidecar_files() {
        let (Some(name), source) = (file.to_str(), packaged.work_dir.join(&file)) else {
            continue;
        };
        super::super::replace_service_binary_staged(
            &source,
            &directory.join(&file),
            name,
            20,
            Duration::from_millis(150),
            super::apply_service_exe_acl,
            |from, to| std::fs::rename(from, to),
            super::schedule_delete_on_reboot,
        )?;
    }
    Ok(())
}
