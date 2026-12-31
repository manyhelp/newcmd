//! Optional per-task preflight checks for duplicate processes and listening ports.
use crate::config::{Pane, TaskKind};
use std::borrow::Cow;
use std::io;
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE,
    LocalFree, RtlNtStatusToDosError, STATUS_PROCESS_IS_TERMINATING, UNICODE_STRING,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

// Derive the same key for a script file and for the last component of a
// module name. Name-only protection is opt-in and can span working directories.
fn module_file(module: &str) -> Option<String> {
    let name = module.rsplit('.').next()?;
    (!name.is_empty()).then(|| format!("{name}.py"))
}

fn target_name(pane: &Pane) -> Option<Cow<'_, str>> {
    if pane.kind == TaskKind::Python && pane.module {
        module_file(&pane.script).map(Cow::Owned)
    } else {
        Path::new(&pane.script)
            .file_name()?
            .to_str()
            .map(Cow::Borrowed)
    }
}

// Called under the workspace lock, including for launches still preparing the
// interpreter. Only inspect configuration here, never the filesystem or OS.
pub(crate) fn conflict(pane: &Pane, other: &Pane) -> Option<String> {
    if pane.kind == other.kind
        && pane.script.eq_ignore_ascii_case(&other.script)
        && pane.cwd.eq_ignore_ascii_case(&other.cwd)
        && (pane.kind != TaskKind::Python
            || (pane.python.eq_ignore_ascii_case(&other.python)
                && pane.module == other.module
                && pane.python_args == other.python_args))
        && pane.env == other.env
        && pane.args == other.args
    {
        return Some(format!("相同任务已在「{}」运行或启动中。", other.name));
    }
    if pane.kind == other.kind
        && (pane.check_external || other.check_external)
        && let Some(name) = target_name(pane)
        && target_name(other).is_some_and(|n| n.eq_ignore_ascii_case(&name))
    {
        return Some(format!(
            "已启用同名检查，{name} 已在「{}」运行或启动中。",
            other.name
        ));
    }
    pane.check_ports
        .iter()
        .find(|port| other.check_ports.contains(port))
        .map(|port| format!("TCP 端口 {port} 已由运行或启动中的「{}」保留。", other.name))
}

fn matches_file(path: &str, script: &str) -> bool {
    Path::new(path)
        .file_name()
        .is_some_and(|s| s.eq_ignore_ascii_case(script))
}

fn matches_arguments(args: impl Iterator<Item = String>, script: &str) -> bool {
    let mut argv = args.skip(1);
    let mut skip_first_line = false;
    let mut options = true;
    while let Some(arg) = argv.next() {
        // Stop at the entry point. Paths passed as ordinary program arguments
        // cannot designate another running script.
        if !options || !arg.starts_with('-') || arg == "-" {
            if skip_first_line
                && Path::new(&arg).extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd")
                })
            {
                // Older launchers: python -x launcher.bat script.py [args].
                return argv.next().is_some_and(|path| matches_file(&path, script));
            }
            return matches_file(&arg, script);
        }
        if arg == "--" {
            options = false;
            continue;
        }
        if arg == "--check-hash-based-pycs" {
            argv.next();
            continue;
        }
        if arg.starts_with("--") {
            continue;
        }
        // CPython permits joined short options as well as separate arguments.
        for (i, option) in arg.char_indices().skip(1) {
            match option {
                'm' | 'c' | 'W' | 'X' => {
                    let suffix = &arg[i + 1..];
                    let value = if suffix.is_empty() {
                        argv.next()
                    } else {
                        Some(suffix.to_owned())
                    };
                    let Some(value) = value else { return false };
                    match option {
                        'm' => {
                            return module_file(&value)
                                .is_some_and(|s| s.eq_ignore_ascii_case(script));
                        }
                        // Earlier wrappers used -c <runpy.run_path code> script.py.
                        'c' => {
                            return value.contains("runpy.run_path")
                                && argv.next().is_some_and(|path| matches_file(&path, script));
                        }
                        _ => break,
                    }
                }
                'x' => skip_first_line = true,
                _ => {}
            }
        }
    }
    false
}

fn matches_command_line(command: &[u16], script: &str) -> io::Result<bool> {
    // CommandLineToArgvW allocates one block for argv and all terminated arguments.
    if command.len() < 2 || command.last() != Some(&0) || command[0] == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut count = 0;
    let argv = unsafe { CommandLineToArgvW(command.as_ptr(), &mut count) };
    if argv.is_null() {
        return Err(io::Error::last_os_error());
    }
    let args = unsafe { std::slice::from_raw_parts(argv, count as usize) };
    let found = matches_arguments(
        args.iter().map(|&arg| unsafe {
            let mut len = 0;
            while *arg.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(arg, len))
        }),
        script,
    );
    unsafe { LocalFree(argv.cast()) };
    Ok(found)
}

fn cmd_token(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    if let Some(tail) = input.strip_prefix('"') {
        return tail.split_once('"');
    }
    let end = input
        .find([' ', '\t', '\r', '\n', '&', '|', '>', '<'])
        .unwrap_or(input.len());
    (end > 0).then(|| input.split_at(end))
}

// cmd.exe does not use CRT argument quoting after /C or /K. In particular,
// /S /C ""path with spaces\job.cmd" "arg"" has a wrapper pair of quotes.
// Only match a directly invoked batch or CALL target, never an ordinary
// argument to another command, or text appearing later in a command chain.
fn matches_batch(line: &str, target: &str) -> bool {
    let Some((_, mut tail)) = cmd_token(line) else {
        return false;
    };
    loop {
        let Some(option) = tail.trim_start().strip_prefix('/') else {
            return false;
        };
        if option.starts_with(['c', 'C', 'k', 'K']) {
            tail = option[1..].trim();
            break;
        }
        let Some(next) = option.find([' ', '\t', '/']) else {
            return false;
        };
        tail = &option[next..];
    }
    if let Some(inner) = tail.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        && (inner.starts_with('"')
            || inner.starts_with('@')
            || inner
                .split_ascii_whitespace()
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("call")))
    {
        tail = inner;
    }
    let Some((mut entry, args)) = cmd_token(tail.strip_prefix('@').unwrap_or(tail)) else {
        return false;
    };
    if entry.eq_ignore_ascii_case("call") {
        let Some((file, _)) = cmd_token(args) else {
            return false;
        };
        entry = file;
    }
    // Reject a quoted command such as "echo C:\dir\job.cmd" as a filename.
    if entry.contains(':') && !Path::new(entry).is_absolute() {
        return false;
    }
    matches_file(entry, target)
}

fn process_matches(pid: u32, kind: TaskKind, script: &str) -> io::Result<bool> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        // A short-lived process can disappear after the snapshot.
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(false);
        }
        return Err(err);
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    // The system returns UNICODE_STRING followed by its text in our own aligned
    // buffer. Its length is a 16-bit byte count. No remote-memory access needed.
    let header_size = size_of::<UNICODE_STRING>();
    let capacity = (header_size + u16::MAX as usize + 2).div_ceil(size_of::<usize>());
    let mut buffer = vec![0usize; capacity];
    let mut returned = 0;
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer[..]) as u32,
            &mut returned,
        )
    };
    if status == STATUS_PROCESS_IS_TERMINATING {
        return Ok(false);
    }
    if status < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    let info = unsafe { &*buffer.as_ptr().cast::<UNICODE_STRING>() };
    let length = info.Length as usize;
    let base = buffer.as_ptr().addr();
    let end = base + size_of_val(&buffer[..]);
    if info.Buffer.addr() < base + header_size
        || info.Buffer.addr() > end - length - 2
        || !info.Buffer.is_aligned()
        || !length.is_multiple_of(2)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let command = unsafe { std::slice::from_raw_parts(info.Buffer, length / 2 + 1) };
    if kind == TaskKind::Batch {
        return Ok(matches_batch(
            &String::from_utf16_lossy(&command[..length / 2]),
            script,
        ));
    }
    matches_command_line(command, script)
}

fn existing_worker(kind: TaskKind, script: &str) -> io::Result<Option<u32>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while ok != 0 {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        let found = match kind {
            // The image name already identifies an EXE. Avoid opening unrelated
            // processes or requiring access to another user's command line.
            TaskKind::Exe => name.eq_ignore_ascii_case(script),
            TaskKind::Batch => {
                name.eq_ignore_ascii_case("cmd.exe")
                    && process_matches(entry.th32ProcessID, kind, script)?
            }
            TaskKind::Python => {
                (name.eq_ignore_ascii_case("python.exe")
                    || name.eq_ignore_ascii_case("pythonw.exe"))
                    && process_matches(entry.th32ProcessID, kind, script)?
            }
        };
        if found {
            return Ok(Some(entry.th32ProcessID));
        }
        ok = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(err);
    }
    Ok(None)
}

fn occupied_port(family: u16, protected: &[u16]) -> io::Result<Option<u16>> {
    // Both tables consist of a DWORD row count and DWORD-aligned rows.
    let (stride, offset) = if family == AF_INET {
        (
            size_of::<MIB_TCPROW_OWNER_PID>(),
            offset_of!(MIB_TCPROW_OWNER_PID, dwLocalPort),
        )
    } else {
        (
            size_of::<MIB_TCP6ROW_OWNER_PID>(),
            offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalPort),
        )
    };
    let mut table = vec![0u32; 1024];
    for _ in 0..4 {
        let mut bytes = size_of_val(&table[..]) as u32;
        let status = unsafe {
            GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &mut bytes,
                0,
                family.into(),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            table.resize((bytes as usize).div_ceil(4), 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let rows = table[1..].chunks_exact(stride / 4);
        let count = table[0] as usize;
        if count > rows.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return Ok(rows
            .take(count)
            .map(|row| u16::from_be(row[offset / 4] as u16))
            .find(|port| protected.contains(port)));
    }
    Err(io::ErrorKind::WouldBlock.into())
}

pub fn check(pane: &Pane) -> Result<(), String> {
    if pane.check_external {
        let script = target_name(pane).ok_or("无法识别目标名称，已取消启动。")?;
        if let Some(pid) = existing_worker(pane.kind, &script)
            .map_err(|e| format!("无法核实已有进程，已取消启动 {script}（{e}）"))?
        {
            return Err(format!(
                "检测到同名目标 {script} 已在运行（PID {pid}），请先核对进程归属。"
            ));
        }
    }
    if !pane.check_ports.is_empty() {
        for family in [AF_INET, AF_INET6] {
            if let Some(port) = occupied_port(family, &pane.check_ports)
                .map_err(|e| format!("无法核实 TCP 监听端口，已取消启动「{}」（{e}）", pane.name))?
            {
                return Err(format!(
                    "{port} 端口已被占用，已取消启动「{}」。",
                    pane.name
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};

    #[test]
    fn name_protection_is_optional_and_symmetric() {
        let mut a = Pane {
            script: r"D:\项目一\Job.PY".into(),
            ..Default::default()
        };
        let mut b = Pane {
            script: r"C:\工具\job.py".into(),
            ..Default::default()
        };
        assert!(conflict(&a, &b).is_none());
        b.check_external = true;
        assert!(conflict(&a, &b).is_some());
        assert!(conflict(&b, &a).is_some());
        a.module = true;
        a.script = "package.job".into();
        assert!(conflict(&a, &b).is_some());
        a.script = "package.some_job".into();
        assert!(conflict(&a, &b).is_none());
        b.check_ports = vec![4100, 4101];
        a.check_ports = vec![4102];
        assert!(conflict(&a, &b).is_none());
        b.check_external = false;
        a.check_ports.push(4101);
        assert!(conflict(&a, &b).unwrap().contains("4101"));
    }

    #[test]
    fn same_command_is_protected_even_with_different_launch_options() {
        let a = Pane {
            script: "job.py".into(),
            ..Default::default()
        };
        let mut b = a.clone();
        b.prefer_env = true;
        assert!(conflict(&a, &b).is_some());
        b.prefer_env = false;
        b.user_site = crate::config::UserSite::Disable;
        assert!(conflict(&a, &b).is_some());
        b.args.push("another".into());
        assert!(conflict(&a, &b).is_none());
    }

    #[test]
    fn native_conflicts_use_the_real_task_kind_and_entry_point() {
        for (kind, file) in [
            (TaskKind::Exe, "service.exe"),
            (TaskKind::Batch, "service.cmd"),
            (TaskKind::Batch, "service.bat"),
        ] {
            let a = Pane {
                kind,
                script: format!(r"C:\应用\{file}"),
                ..Default::default()
            };
            let mut b = a.clone();
            b.python = "unused".to_owned();
            b.module = true;
            b.python_args.push("-s".to_owned());
            assert!(conflict(&a, &b).is_some());
            b.args.push("another".to_owned());
            assert!(conflict(&a, &b).is_none());
            b.script = format!(r"D:\Other\{}", file.to_uppercase());
            assert!(conflict(&a, &b).is_none());
            b.check_external = true;
            assert!(conflict(&a, &b).is_some());
            assert!(conflict(&b, &a).is_some());
            let mut python = a.clone();
            python.kind = TaskKind::Python;
            assert!(conflict(&python, &b).is_none());
            python.check_ports = vec![4102];
            b.check_ports = vec![4102];
            assert!(conflict(&python, &b).unwrap().contains("4102"));
        }
    }

    #[test]
    fn batch_guard_checks_the_command_position_only() {
        for (line, expected) in [
            (
                r#""C:\Windows\System32\cmd.exe" /d /v:off /s /c ""D:\中文 路径\JOB.CMD" "参数 1" "x & y"""#,
                true,
            ),
            (r#"cmd.exe /Q /D /K "D:\目录\job.cmd" "#, true),
            (r#"cmd.exe /d/s/c""D:\目录\job.cmd"""#, true),
            (r#"cmd /c "call "C:\apps\job.cmd" hello""#, true),
            (r#"cmd /C @call "D:\my app\job.cmd" other.cmd"#, true),
            (r"cmd /c job.cmd&&echo done", true),
            (r#"cmd.exe /d /c ""D:\other.cmd" "D:\job.cmd"""#, false),
            (r#"cmd.exe /d /c echo "D:\job.cmd""#, false),
            (r#"cmd.exe /d /c "echo C:\dir\job.cmd""#, false),
            (r#"cmd.exe /c call other.cmd job.cmd"#, false),
            (r"cmd.exe /c echo hello && job.cmd", false),
            (r"cmd.exe /c newjob.cmd", false),
            (r"cmd.exe /c job.bat", false),
            (r"cmd.exe /c job.cmd.old", false),
            (r"cmd.exe /c", false),
            (r"cmd.exe /d", false),
            (r"cmd.exe", false),
            (r#"cmd.exe /c "unclosed\job.cmd"#, false),
        ] {
            assert_eq!(matches_batch(line, "job.cmd"), expected, "{line}");
        }
        assert!(matches_batch(
            r#"cmd.exe /c ""C:\工作 目录\本地 工具.BAT" --port 123""#,
            "本地 工具.bat"
        ));
    }

    #[test]
    fn identify_entry_point_without_matching_program_arguments() {
        for (command, expected) in [
            (r#"python -x "D:\文件 夹\launcher.bat" job.py marker"#, true),
            (r#"python -u "C:\my dir\JOB.PY""#, true),
            (
                r#"python -s -c "import runpy; runpy.run_path(path)" job.py"#,
                true,
            ),
            (r#"python -c "print(42)" job.py"#, false),
            ("python -m example.job", true),
            ("python -mjob", true),
            ("python -um example.job", true),
            ("python -m other_job job.py", false),
            ("python -m example.job.extra", false),
            ("python -- job.py", true),
            ("python -X utf8 -Wignore job.py", true),
            ("python -X job.py other.py", false),
            ("python another_job.py", false),
            ("python job.py.bak", false),
            ("python other.py -m job", false),
            ("python other.py job.py", false),
            ("python -x other.py job.py", false),
            ("python - job.py", false),
        ] {
            let wide: Vec<_> = command.encode_utf16().chain([0]).collect();
            assert_eq!(
                matches_command_line(&wide, "job.py").unwrap(),
                expected,
                "{command}"
            );
        }
        let wide: Vec<_> = r"pythonw D:\app\界面.pyw"
            .encode_utf16()
            .chain([0])
            .collect();
        assert!(matches_command_line(&wide, "界面.PYW").unwrap());
    }

    #[test]
    fn only_explicit_all_clear_allows_a_protected_launch() {
        assert!(matches_command_line(&[], "worker.py").is_err());
        assert!(matches_command_line(&[0], "worker.py").is_err());
        assert!(
            !process_matches(
                std::process::id(),
                TaskKind::Python,
                "nonexistent_script.py"
            )
            .unwrap()
        );
    }

    #[test]
    fn port_guard_works_independently_on_both_ip_families() {
        let mut pane = Pane {
            script: "arbitrary.py".into(),
            ..Default::default()
        };
        let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = ipv4.local_addr().unwrap().port();
        assert_eq!(occupied_port(AF_INET, &[port]).unwrap(), Some(port));
        assert!(check(&pane).is_ok());
        pane.check_ports = vec![port];
        assert!(check(&pane).unwrap_err().contains(&port.to_string()));
        if let Ok(ipv6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) {
            let port = ipv6.local_addr().unwrap().port();
            assert_eq!(occupied_port(AF_INET6, &[port]).unwrap(), Some(port));
            pane.check_ports = vec![port];
            assert!(check(&pane).unwrap_err().contains(&port.to_string()));
        }
    }
}
