//! Narrow Win32 launcher for prepared Python, EXE and batch tasks.
//! Windows creates the hidden screen buffer at the requested size; all real
//! I/O uses separate pipes. No console attachment or process-wide changes.
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USECOUNTCHARS,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

// Another Command::spawn (Conda activation) must not accidentally inherit
// a transient handle. Protect just creation, never a child wait or pipe I/O.
pub static INHERITANCE: Mutex<()> = Mutex::new(());

pub struct Child {
    process: OwnedHandle,
    suspended: Option<OwnedHandle>,
    id: u32,
    pub stdin: Option<File>,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
}

impl AsRawHandle for Child {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        self.process.as_raw_handle()
    }
}

fn ok(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
impl Child {
    pub fn id(&self) -> u32 {
        self.id
    }
    pub fn resume(&mut self) -> io::Result<()> {
        let thread = &mut self.suspended;
        let handle = thread
            .as_ref()
            .ok_or_else(|| io::Error::other("Process already resumed"))?;
        // SAFETY: this is the original thread owned since CreateProcessW.
        match unsafe { ResumeThread(handle.as_raw_handle()) } {
            1 => {
                thread.take();
                Ok(())
            }
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("Unexpected suspend count")),
        }
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.stdin.take();
        let mut code = 0;
        // SAFETY: the process handle remains live for both calls.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), INFINITE) != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            ok(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))?;
        }
        Ok(ExitStatus::from_raw(code))
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.suspended.is_some() {
            // SAFETY: on assignment/setup failure no user code should run.
            unsafe {
                TerminateProcess(self.process.as_raw_handle(), 1);
            }
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn units(s: &OsStr) -> io::Result<Vec<u16>> {
    let u: Vec<_> = s.encode_wide().collect();
    if u.contains(&0) {
        return Err(invalid("Embedded NUL in process parameters"));
    }
    Ok(u)
}
fn terminated(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut v = units(s)?;
    v.push(0);
    Ok(v)
}

fn command_line(command: &Command) -> io::Result<Vec<u16>> {
    let quote = b'"' as u16;
    let slash = b'\\' as u16;
    let mut line = vec![quote];
    let program = units(command.get_program())?;
    if program.contains(&quote) || program.is_empty() {
        return Err(invalid("Invalid executable name"));
    }
    line.extend(program);
    line.push(quote);
    for arg in command.get_args() {
        line.push(b' ' as u16);
        let units = units(arg)?;
        // Leave plain switches (notably py.exe version selectors) unquoted.
        if !units.is_empty() && !units.iter().any(|&u| u == quote || u == 32 || u == 9) {
            line.extend(units);
            continue;
        }
        line.push(quote);
        let mut n = 0;
        for u in units {
            if u == slash {
                n += 1;
                continue;
            }
            // The CRT consumes pairs of backslashes immediately before a
            // quote; a leftover odd backslash escapes that quote.
            if u == quote {
                n = 2 * n + 1
            }
            line.extend(std::iter::repeat_n(slash, n));
            line.push(u);
            n = 0;
        }
        line.extend(std::iter::repeat_n(slash, n * 2));
        line.push(quote);
    }
    line.push(0);
    if line.len() > 32767 {
        return Err(invalid("Command line exceeds Windows limit"));
    }
    Ok(line)
}

struct Key(Vec<u16>);
impl Ord for Key {
    fn cmp(&self, rhs: &Self) -> Ordering {
        // SAFETY: pointers refer to the two non-empty UTF-16 slices throughout.
        unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                self.0.len() as i32,
                rhs.0.as_ptr(),
                rhs.0.len() as i32,
                1,
            )
        }
        .cmp(&CSTR_EQUAL)
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}
impl PartialEq for Key {
    fn eq(&self, rhs: &Self) -> bool {
        self.cmp(rhs) == Ordering::Equal
    }
}
impl Eq for Key {}

// Command exposes overrides/removals, but not the env_clear bit. The Conda
// preparation path represents clearing as explicit removals before overrides.
fn environment(command: &Command) -> io::Result<Vec<u16>> {
    let mut vars = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        if !key.is_empty() {
            vars.insert(Key(units(&key)?), units(&value)?);
        }
    }
    for (key, value) in command.get_envs() {
        let key = Key(units(key)?);
        if key.0.is_empty() || key.0.contains(&(b'=' as u16)) {
            return Err(invalid("Invalid environment name"));
        }
        vars.remove(&key);
        if let Some(value) = value {
            vars.insert(key, units(value)?);
        }
    }
    let mut block = Vec::new();
    for (key, value) in vars {
        block.extend(key.0);
        block.push(b'=' as u16);
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0)
    }
    block.push(0);
    Ok(block)
}

fn executable(command: &Command) -> io::Result<PathBuf> {
    let path = Path::new(command.get_program());
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    // Production passes absolute paths (including the original venv shim).
    // Host tests may request python.exe by name.
    if path.components().count() > 1 {
        return std::path::absolute(path);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(path))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Program not found on PATH"))
}

// Return the parent endpoint first. Only the child endpoint is inheritable.
fn pipe(child_reads: bool) -> io::Result<(File, OwnedHandle)> {
    let (mut r, mut w) = (null_mut(), null_mut());
    // SAFETY: successful CreatePipe returns distinct synchronous handles,
    // immediately owned by this function. Error paths close both endpoints.
    unsafe {
        ok(CreatePipe(&mut r, &mut w, null(), 0))?;
        let (r, w) = (
            OwnedHandle::from_raw_handle(r),
            OwnedHandle::from_raw_handle(w),
        );
        let (parent, child) = if child_reads { (w, r) } else { (r, w) };
        ok(SetHandleInformation(
            child.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        ))?;
        Ok((File::from(parent), child))
    }
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: only created after successful initialization. The backing
        // storage and handle array are declared first so they outlive us.
        unsafe { DeleteProcThreadAttributeList(self.0) }
    }
}

pub fn spawn(spec: crate::launch::Launch, job: &OwnedHandle) -> io::Result<Child> {
    let command = &spec.command;
    let exe = terminated(executable(command)?.as_os_str())?;
    // cmd.exe /S /C consumes an outer quoted string, not CRT argv.
    let mut line = match spec.batch_line {
        Some(line) => line,
        None => command_line(command)?,
    };
    let cwd = command
        .get_current_dir()
        .map(|p| terminated(p.as_os_str()))
        .transpose()?;
    let env = environment(command)?;
    let _guard = INHERITANCE.lock().unwrap();
    let (stdin, input) = pipe(true)?;
    let (stdout, output) = pipe(false)?;
    let (stderr, error) = pipe(false)?;
    let handles = [
        input.as_raw_handle(),
        output.as_raw_handle(),
        error.as_raw_handle(),
    ];
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: request the required size before allocating pointer-aligned
    // attribute storage. All referenced buffers live through CreateProcessW.
    unsafe {
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        ok(InitializeProcThreadAttributeList(list, 1, 0, &mut bytes))?;
        let attrs = Attributes(list);
        ok(UpdateProcThreadAttribute(
            attrs.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        ))?;
        let si = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USECOUNTCHARS | STARTF_USESTDHANDLES,
                dwXCountChars: 120,
                dwYCountChars: 48,
                hStdInput: handles[0],
                hStdOutput: handles[1],
                hStdError: handles[2],
                ..Default::default()
            },
            lpAttributeList: attrs.0,
        };
        ok(CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            env.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |p| p.as_ptr()),
            std::ptr::from_ref(&si).cast(),
            &mut info,
        ))?;
        let child = Child {
            process: OwnedHandle::from_raw_handle(info.hProcess),
            suspended: Some(OwnedHandle::from_raw_handle(info.hThread)),
            id: info.dwProcessId,
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr: Some(stderr),
        };
        ok(AssignProcessToJobObject(
            job.as_raw_handle(),
            child.process.as_raw_handle(),
        ))?;
        Ok(child)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    #[test]
    fn crt_round_trip() {
        let args = [
            r"C:\With spaces\py.exe",
            "-3.11",
            "",
            "中文 🦀",
            "a\tb",
            r#"\""#,
            r#"aa\\"bb"#,
            r#"c d\\"#,
            r"C:\end\",
            "a&b=%ok%",
        ];
        let mut c = Command::new(args[0]);
        c.args(&args[1..]);
        let line = command_line(&c).unwrap();
        assert!(String::from_utf16_lossy(&line).starts_with(r#""C:\With spaces\py.exe" -3.11 "#));
        let mut count = 0;
        // SAFETY: CommandLineToArgvW returns one LocalAlloc block with
        // count pointers to NUL-terminated strings.
        unsafe {
            let argv = CommandLineToArgvW(line.as_ptr(), &mut count);
            assert!(!argv.is_null());
            let parsed = std::slice::from_raw_parts(argv, count as usize)
                .iter()
                .map(|&p| {
                    let mut n = 0;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
                })
                .collect::<Vec<_>>();
            LocalFree(argv.cast());
            assert_eq!(parsed, args);
        }
        assert!(command_line(c.arg("bad\0value")).is_err());
    }

    #[test]
    fn unicode_environment_override_inherit_remove() {
        let mut c = Command::new("python.exe");
        c.env("pAtH", "路径=值").env_remove("TEMP").env("EMPTY", "");
        let env = environment(&c).unwrap();
        assert!(env.ends_with(&[0, 0]));
        let entries = String::from_utf16_lossy(&env);
        let pairs: Vec<_> = entries
            .split('\0')
            .filter_map(|s| s.split_once('='))
            .collect();
        let values = |name: &str| {
            pairs
                .iter()
                .filter_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(*v))
                .collect::<Vec<_>>()
        };
        assert_eq!(values("PATH"), ["路径=值"]);
        assert_eq!(values("EMPTY"), [""]);
        assert!(values("temp").is_empty());
        assert_eq!(values("SystemRoot"), [std::env::var("SystemRoot").unwrap()]);
    }

    #[test]
    fn suspended_piped_python_round_trip() {
        let mut c = Command::new(
            std::env::var_os("NEWCMD_TEST_PYTHON").unwrap_or_else(|| "python.exe".into()),
        );
        let args = ["a b", "", r#"\""#, r#"abc \"#, "中文"];
        c.args([
            "-I",
            "-S",
            "-X",
            "utf8",
            "-c",
            r#"import sys,os
assert os.getenv("NEWCMD_PIPE_TEST")=="ok"
assert sys.argv[1:]==['a b','','\\"','abc \\','中文']
print(input())
print('err',file=sys.stderr)
"#,
        ])
        .args(args)
        .env("NEWCMD_PIPE_TEST", "ok");
        // SAFETY: this test owns the newly created unnamed job.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        assert!(!raw.is_null());
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut p = spawn(c.into(), &job).unwrap();
        assert_ne!(p.id(), 0);
        p.resume().unwrap();
        p.stdin
            .take()
            .unwrap()
            .write_all("测试\n".as_bytes())
            .unwrap();
        let status = p.wait().unwrap();
        let (mut stdout, mut stderr) = (String::new(), String::new());
        p.stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        p.stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        assert!(status.success(), "{stderr}");
        assert_eq!(stdout.trim(), "测试");
        assert_eq!(stderr.trim(), "err");
    }
}
