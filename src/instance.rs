//! Only the first process in a Windows logon session may load a workspace.
//! Keep the directory lock for interoperability with older portable builds.
use super::*;

struct Lock(HANDLE);

impl Lock {
    unsafe fn acquire(name: &str) -> Result<Option<Self>, String> {
        let name = wide(&format!(r"Local\{name}"));
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        if handle.is_null() {
            return Err(format!(
                "无法创建实例锁 · {}",
                std::io::Error::last_os_error()
            ));
        }
        // The lifetime of the named object controls admission. The secondary
        // must close its duplicate handle immediately, including during startup.
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let lock = Self(handle);
        Ok((!exists).then_some(lock))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub(super) struct Instance {
    _session: Lock,
    _directory: Lock,
    prop: Vec<u16>,
}

const SINGLE: &str = "NewCmd.Native.SingleInstance";

impl Instance {
    pub(super) unsafe fn claim(
        file: &Path,
        class: &[u16],
        start_group: bool,
        tray: bool,
    ) -> Result<Option<Self>, String> {
        let mut hash = DefaultHasher::new();
        file.to_string_lossy().to_lowercase().hash(&mut hash);
        let key = format!("NewCmd.Native.{:x}", hash.finish());
        let prop = wide(&key);
        let session = Lock::acquire(SINGLE)?;
        let legacy = session.is_some();
        // Older portable builds hold only the directory lock and use the same window class.
        if let Some(session) = session
            && let Some(directory) = Lock::acquire(&key)?
            && FindWindowW(class.as_ptr(), null()).is_null()
        {
            return Ok(Some(Self {
                _session: session,
                _directory: directory,
                prop,
            }));
        }
        let ready = wide(SINGLE);
        for _ in 0..60 {
            let other = FindWindowW(class.as_ptr(), null());
            if !other.is_null() {
                let same = !GetPropW(other, prop.as_ptr()).is_null();
                if legacy || same || !GetPropW(other, ready.as_ptr()).is_null() {
                    // Never start or hide another directory's tasks by accident.
                    let flags = if same {
                        start_group as usize | ((tray as usize) << 1)
                    } else {
                        0
                    };
                    if flags & 2 == 0 {
                        let mut pid = 0;
                        GetWindowThreadProcessId(other, &mut pid);
                        if pid != 0 {
                            AllowSetForegroundWindow(pid);
                        }
                        let popup = GetLastActivePopup(other);
                        if popup != other && IsWindowVisible(popup) != 0 {
                            SetForegroundWindow(popup);
                        }
                    }
                    PostMessageW(other, RAISE, flags, 0);
                    return Ok(None);
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        // A slow or busy owner must not cause more windows or repeated error dialogs.
        Ok(None)
    }

    pub(super) unsafe fn ready(&self, window: HWND) {
        SetPropW(window, self.prop.as_ptr(), 1usize as _);
        SetPropW(window, wide(SINGLE).as_ptr(), 1usize as _);
    }
}
