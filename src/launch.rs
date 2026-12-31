//! The native launcher always receives an absolute executable path. Only a
//! batch task uses the Windows command interpreter. EXE arguments bypass it.
use crate::config::{Config, Pane, TaskKind, clean_target};
use std::{
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

pub struct Launch {
    pub command: Command,
    pub kind: TaskKind,
    pub batch_line: Option<Vec<u16>>,
}

impl From<Command> for Launch {
    fn from(command: Command) -> Self {
        Self {
            command,
            kind: TaskKind::Python,
            batch_line: None,
        }
    }
}

impl Pane {
    pub fn launcher_label(&self) -> &str {
        match self.kind {
            TaskKind::Python => &self.python,
            TaskKind::Exe => "EXE",
            TaskKind::Batch => "批处理 · cmd.exe",
        }
    }
}

fn batch_literal(value: &str) -> Result<(), String> {
    // /V:OFF disables delayed ! expansion. Percent expansion still occurs
    // inside quotes, and a literal quote could end the protected argument.
    if value.contains(['%', '"', '\r', '\n', '\0']) {
        return Err(
            "批处理路径和参数不支持百分号、英文双引号或换行。每行一个参数，含空格也无需加引号。"
                .into(),
        );
    }
    Ok(())
}

pub fn validate_native(pane: &Pane) -> Result<(), String> {
    if pane.module {
        return Err("EXE 和批处理请填写文件路径，并移除旧配置中的 module 字段。".into());
    }
    let file = clean_target(&pane.script);
    let suffix = Path::new(file).extension().unwrap_or_default();
    match pane.kind {
        TaskKind::Exe if !suffix.eq_ignore_ascii_case("exe") => {
            return Err("请选择 .exe 可执行文件。".into());
        }
        TaskKind::Batch => {
            if !suffix.eq_ignore_ascii_case("bat") && !suffix.eq_ignore_ascii_case("cmd") {
                return Err("请选择 .bat 或 .cmd 批处理文件。".into());
            }
            batch_literal(file)?;
            for arg in &pane.args {
                batch_literal(arg)?;
            }
        }
        _ => {}
    }
    if file.contains(['\r', '\n', '\0', '"']) || pane.args.iter().any(|a| a.contains('\0')) {
        return Err("任务路径或程序参数中含无效字符。".into());
    }
    Ok(())
}

fn command_processor() -> Result<PathBuf, String> {
    // Don't search the project directory, user-supplied PATH or COMSPEC.
    let mut buf = [0u16; 512];
    // SAFETY: buf is writable for the declared length. Verify the returned count.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err("无法确定 Windows 系统目录".into());
    }
    let shell = PathBuf::from(String::from_utf16(&buf[..n]).map_err(|_| "系统目录编码无效")?)
        .join("cmd.exe");
    if !shell.is_file() {
        return Err("找不到 Windows 系统的 cmd.exe".into());
    }
    Ok(shell)
}

fn batch_line(shell: &Path, file: &Path, args: &[String]) -> Result<Vec<u16>, String> {
    // The outer quote pair belongs to /S /C, each inner pair protects
    // one literal. No CALL reparsing and no CMD syntax in user arguments.
    let file = file.to_str().ok_or("批处理文件路径编码无效")?;
    batch_literal(file)?;
    let mut line = format!("\"{}\" /D /V:OFF /S /C \"\"{}\"", shell.display(), file);
    for arg in args {
        batch_literal(arg)?;
        line.push_str(" \"");
        line.push_str(arg);
        line.push('"');
    }
    line.push('"');
    let mut utf16: Vec<_> = line.encode_utf16().collect();
    if utf16.len() > 8191 {
        return Err("批处理命令超过 cmd.exe 的 8191 字符限制。".into());
    }
    utf16.push(0);
    Ok(utf16)
}

fn paths(pane: &Pane) -> Result<(PathBuf, PathBuf), String> {
    let file = Path::new(clean_target(&pane.script));
    let folder = clean_target(&pane.cwd);
    let resolve = |p: &Path| -> Result<PathBuf, String> {
        let path = if p.is_absolute() {
            p.to_owned()
        } else {
            Config::directory()?.join(p)
        };
        std::path::absolute(path).map_err(|e| format!("路径无效：{e}"))
    };
    let (file, cwd) = if folder.is_empty() {
        let file = resolve(file)?;
        let cwd = file.parent().ok_or("请指定有效的程序路径")?.to_owned();
        (file, cwd)
    } else {
        let cwd = resolve(Path::new(folder))?;
        (resolve(&cwd.join(file))?, cwd)
    };
    if !cwd.is_dir() {
        return Err(format!("工作目录无效：{}", cwd.display()));
    }
    if !file.is_file() {
        return Err(format!("找不到任务文件：{}", file.display()));
    }
    Ok((file, cwd))
}

pub fn prepare(pane: &Pane) -> Result<Launch, String> {
    if pane.kind.is_python() {
        return crate::python::command(pane).map(Launch::from);
    }
    pane.validate_options()?;
    let (file, cwd) = paths(pane)?;
    let (mut command, batch_line) = match pane.kind {
        TaskKind::Exe => {
            let mut command = Command::new(&file);
            command.args(&pane.args);
            (command, None)
        }
        TaskKind::Batch => {
            let shell = command_processor()?;
            let line = batch_line(&shell, &file, &pane.args)?;
            (Command::new(shell), Some(line))
        }
        TaskKind::Python => unreachable!(),
    };
    if pane
        .env
        .iter()
        .any(|(k, v)| k.is_empty() || k.contains(['=', '\0']) || v.contains('\0'))
    {
        return Err("自定义环境变量名称或内容无效。".into());
    }
    command.current_dir(cwd).envs(&pane.env);
    Ok(Launch {
        command,
        kind: pane.kind,
        batch_line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_workspaces_and_native_types() {
        let old: Pane = serde_json::from_str(r#"{"script":"main.py"}"#).unwrap();
        assert!(old.kind.is_python());
        assert!(serde_json::to_value(&old).unwrap().get("kind").is_none());
        for label in ["cmd", "bat", "batch"] {
            let mut t: Pane =
                serde_json::from_value(serde_json::json!({"kind":label,"script":"工作.cmd"}))
                    .unwrap();
            assert_eq!(t.kind, TaskKind::Batch);
            assert_eq!(serde_json::to_value(&t).unwrap()["kind"], "batch");
            t.validate_options().unwrap();
            t.kind = TaskKind::Exe;
            assert!(t.validate_options().is_err());
            t.script = "\u{202a}\"D:\\program files\\job.EXE\"\u{200f}".into();
            assert_eq!(clean_target(&t.script), r"D:\program files\job.EXE");
            t.validate_options().unwrap();
            t.module = true;
            assert!(t.validate_options().is_err());
        }
    }

    #[test]
    fn check_current_test_image_without_opening_other_processes() {
        let task = Pane {
            kind: TaskKind::Exe,
            script: std::env::current_exe().unwrap().display().to_string(),
            check_external: true,
            ..Pane::default()
        };
        let msg = crate::guard::check(&task).unwrap_err();
        assert!(
            msg.contains(&format!("PID {}", std::process::id())),
            "{msg}"
        );
    }

    #[test]
    fn reject_ambiguous_batch_arguments() {
        let cmd = command_processor().unwrap();
        for bad in ["%TEMP%", "a\"b", "a\r", "a\n", "a\0b", &"a".repeat(8192)] {
            assert!(batch_line(&cmd, Path::new("task.cmd"), &[bad.into()]).is_err());
        }
        assert!(batch_line(&cmd, Path::new("%TEMP%\\task.cmd"), &[]).is_err());
    }

    #[test]
    fn direct_exe_uses_target_parent_and_exact_args() {
        let exe = command_processor().unwrap().with_file_name("where.exe");
        let p = Pane {
            kind: TaskKind::Exe,
            script: exe.display().to_string(),
            args: vec!["%TEMP%".into(), "a & b".into()],
            python_args: vec!["-B".into()],
            conda: true,
            ..Pane::default()
        };
        let run = prepare(&p).unwrap();
        assert!(run.batch_line.is_none());
        assert_eq!(run.command.get_program(), exe);
        assert_eq!(run.command.get_current_dir(), exe.parent());
        assert_eq!(
            run.command.get_args().collect::<Vec<_>>(),
            ["%TEMP%", "a & b"]
        );
    }
}
