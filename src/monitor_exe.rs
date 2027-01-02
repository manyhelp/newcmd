//! Resolve a launched executable once, then observe the opened process object.
//! No terminate rights, PID-based stop operation or ongoing process table scan.
use crate::compact_job::Child;
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_FILES, FILETIME, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, DisassociateCurrentThreadFromCallback,
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PTP_CALLBACK_INSTANCE, PTP_WAIT, QueryFullProcessImageNameW,
    SetThreadpoolWait, WaitForSingleObject, WaitForThreadpoolWaitCallbacks,
};

fn created(process: &impl AsRawHandle) -> io::Result<u64> {
    let mut start = FILETIME::default();
    let mut end = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the handle is borrowed and each output is a distinct FILETIME.
    if unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut end,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

fn session(pid: u32) -> io::Result<u32> {
    let mut id = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut id) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(id)
}

fn equal(left: &[u16], right: &[u16]) -> bool {
    // SAFETY: both strings are bounded UTF-16 slices, without trailing NULs.
    left.len() == right.len()
        && unsafe {
            CompareStringOrdinal(
                left.as_ptr(),
                left.len() as i32,
                right.as_ptr(),
                right.len() as i32,
                1,
            ) == CSTR_EQUAL
        }
}

fn normal_path(path: &mut [u16]) -> &[u16] {
    // Convert verbatim drive and UNC paths to the Win32 form returned by
    // QueryFullProcessImageNameW. Do not resolve links or touch network shares.
    if path.starts_with(&[92, 92, 63, 92]) {
        if path.len() >= 8 && equal(&path[4..8], &[85, 78, 67, 92]) {
            path[6] = 92;
            return &path[6..];
        }
        return &path[4..];
    }
    path
}

fn name_offset(path: &[u16]) -> usize {
    path.iter().rposition(|&ch| ch == 92).map_or(0, |i| i + 1)
}

pub struct Search {
    target: Vec<u16>,
    name_at: usize,
    root: u32,
    since: u64,
    session: u32,
}

impl Search {
    pub fn new(cleaned_target: &str, root: &Child) -> io::Result<Self> {
        let path = Path::new(cleaned_target);
        let mut wide = if path.is_absolute() {
            std::path::absolute(path)?
                .as_os_str()
                .encode_wide()
                .collect::<Vec<_>>()
        } else if path.file_name() == Some(path.as_os_str()) {
            path.as_os_str().encode_wide().collect()
        } else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let target = normal_path(&mut wide).to_vec();
        let name_at = name_offset(&target);
        if name_at >= target.len() || target.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            target,
            name_at,
            root: root.id(),
            since: created(root)?,
            session: session(root.id())?,
        })
    }

    fn image_matches(&self, process: &OwnedHandle) -> bool {
        let mut local = [0u16; 512];
        let mut long;
        let mut buf: &mut [u16] = &mut local;
        let mut len = buf.len() as u32;
        // SAFETY: each call receives its buffer capacity in UTF-16 units.
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, buf.as_mut_ptr(), &mut len)
        } == 0
        {
            if io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return false;
            }
            long = vec![0u16; 32768];
            buf = &mut long;
            len = buf.len() as u32;
            if unsafe {
                QueryFullProcessImageNameW(process.as_raw_handle(), 0, buf.as_mut_ptr(), &mut len)
            } == 0
            {
                return false;
            }
        }
        let image = normal_path(&mut buf[..len as usize]);
        if self.name_at == 0 {
            equal(&image[name_offset(image)..], &self.target)
        } else {
            equal(image, &self.target)
        }
    }

    fn candidate(&self, pid: u32) -> Option<OwnedHandle> {
        if pid == 0 || pid == self.root {
            return None;
        }
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: this is a newly opened non-inherited handle. Hold it through
        // validation and monitoring so a recycled PID cannot change the target.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        if created(&process).ok()? < self.since
            || session(pid).ok()? != self.session
            || !self.image_matches(&process)
            || unsafe { WaitForSingleObject(raw, 0) } != WAIT_TIMEOUT
        {
            return None;
        }
        Some(process)
    }

    fn unique_external(&self, members: &[u32]) -> Option<(u32, OwnedHandle)> {
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: a fresh snapshot handle with one owner, including early returns.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut result = None;
        let mut ok = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while ok != 0 {
            let pid = entry.th32ProcessID;
            let name = &entry.szExeFile;
            let end = name.iter().position(|&ch| ch == 0).unwrap_or(name.len());
            if equal(&name[..end], &self.target[self.name_at..])
                && !members.contains(&pid)
                && let Some(handle) = self.candidate(pid)
            {
                if result.is_some() {
                    return None;
                }
                result = Some((pid, handle));
            }
            ok = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        if io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return None;
        }
        result
    }

    /// Recheck in_job on the returned handle before accepting a member PID.
    pub fn find(
        &self,
        members: &[u32],
        external: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Option<Target> {
        for &pid in members {
            if let Some(process) = self.candidate(pid) {
                return Target::watch(pid, process, false, wake);
            }
        }
        if !external || self.name_at == 0 {
            return None;
        }
        let (pid, process) = self.unique_external(members)?;
        Target::watch(pid, process, true, wake)
    }
}

struct Wake(Arc<dyn Fn() + Send + Sync>);

pub struct Target {
    pid: u32,
    process: OwnedHandle,
    external: bool,
    wait: PTP_WAIT,
    _wake: Arc<Wake>,
}

impl Target {
    fn watch(
        pid: u32,
        process: OwnedHandle,
        external: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Option<Self> {
        // The outer Arc gives the Win32 context a stable, thin address. The
        // inner Arc can outlive this wait if cancellation races notification.
        let wake = Arc::new(Wake(Arc::new(wake)));
        // SAFETY: the closure stays at a stable address until Drop drains the wait.
        let wait = unsafe {
            CreateThreadpoolWait(Some(on_exit), Arc::as_ptr(&wake).cast_mut().cast(), null())
        };
        if wait == 0 {
            return None;
        }
        unsafe { SetThreadpoolWait(wait, process.as_raw_handle(), null()) };
        Some(Self {
            pid,
            process,
            external,
            wait,
            _wake: wake,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn external(&self) -> bool {
        self.external
    }

    pub fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    // Called only after the process object has been signalled.
    pub fn status(&self) -> io::Result<std::process::ExitStatus> {
        use std::os::windows::process::ExitStatusExt;
        let mut code = 0;
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::process::ExitStatus::from_raw(code))
    }

    pub fn in_job(&self, job: &OwnedHandle) -> bool {
        let mut member = 0;
        unsafe {
            IsProcessInJob(
                self.process.as_raw_handle(),
                job.as_raw_handle(),
                &mut member,
            ) != 0
                && member != 0
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        // SAFETY: disarm first, then cancel queued work and wait until any
        // running callback has acquired its own reference to the closure.
        unsafe {
            SetThreadpoolWait(self.wait, null_mut(), null());
            WaitForThreadpoolWaitCallbacks(self.wait, 1);
            CloseThreadpoolWait(self.wait);
        }
    }
}

unsafe extern "system" fn on_exit(
    instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _: PTP_WAIT,
    _: u32,
) {
    // SAFETY: Target owns the original Arc until we disassociate. From that
    // point on we touch only this local Arc, never the wait or process handle.
    let wake = unsafe {
        let wake = Arc::clone(&(*context.cast::<Wake>()).0);
        DisassociateCurrentThreadFromCallback(instance);
        wake
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wake()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_and_unc_paths_have_the_same_verbatim_and_win32_forms() {
        for (long, win32) in [
            (r"\\?\C:\Bin\工作.exe", r"c:\bin\工作.EXE"),
            (r"\\?\UNC\HOST\share\a.exe", r"\\host\share\A.exe"),
        ] {
            let mut wide: Vec<_> = long.encode_utf16().collect();
            let plain: Vec<_> = win32.encode_utf16().collect();
            assert!(equal(normal_path(&mut wide), &plain));
            assert!(name_offset(&plain) > 0);
        }
        assert_eq!(name_offset(&[97, 46, 101, 120, 101]), 0);
    }
}
