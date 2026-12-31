use crate::config::{Pane, UserSite};
use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

type Environment = Vec<(String, String)>;
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Serialize, Debug)]
pub struct Interpreter {
    pub path: String,
    pub kind: String,
    pub name: String,
    pub conda_root: String,
}

fn is_alias(name: &str) -> bool {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "py" | "python")
        || name.strip_prefix("python").is_some_and(|version| {
            version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        })
}

fn windows_alias(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case("WindowsApps"))
}

fn search_dirs() -> impl Iterator<Item = PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|dir| dir.is_absolute() && !windows_alias(dir))
        .collect::<Vec<_>>()
        .into_iter()
}

fn resolve_python(input: &str, cwd: &Path) -> Result<PathBuf, String> {
    let input = input.trim().trim_matches('"');
    if input.is_empty() {
        return Err("请指定 Python 解释器".into());
    }
    let lowercase = input.to_ascii_lowercase();
    let mut path = if is_alias(&lowercase) {
        let exe = if lowercase.ends_with(".exe") {
            lowercase
        } else {
            format!("{lowercase}.exe")
        };
        search_dirs()
            .map(|dir| dir.join(&exe))
            .find(|p| p.is_file())
            .ok_or_else(|| format!("在 PATH 中找不到 {input}，请指定实际的 Python 解释器。"))?
    } else {
        cwd.join(input)
    };
    if path.is_dir() {
        let venv = path.join(r"Scripts\python.exe");
        path = if venv.is_file() {
            venv
        } else {
            path.join("python.exe")
        };
    }
    if windows_alias(&path)
        || !path.is_file()
        || !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(format!("找不到可用的 Python 解释器：{}", path.display()));
    }
    // Preserve the venv executable itself, even if it is a symlink.
    std::path::absolute(&path).map_err(|e| format!("解释器路径无效：{e}"))
}

fn base_dir(prefix: &Path) -> Option<&Path> {
    if prefix.join(r"condabin\conda.bat").is_file() {
        return Some(prefix);
    }
    let envs = prefix.parent()?;
    if envs.file_name()?.eq_ignore_ascii_case("envs") {
        return envs
            .parent()
            .filter(|p| p.join(r"condabin\conda.bat").is_file());
    }
    None
}

fn venv_dir(bin: &Path) -> Option<&Path> {
    if bin.file_name()?.eq_ignore_ascii_case("Scripts") {
        return bin.parent().filter(|dir| dir.join("pyvenv.cfg").is_file());
    }
    None
}

fn children(parent: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
}

// PATH often exposes only Scripts or condabin, while a prefix created with
// --prefix can live on an entirely different drive. Never run a probe.
fn path_installation(dir: &Path) -> Option<&Path> {
    let leaf = dir.file_name()?;
    if (leaf.eq_ignore_ascii_case("Scripts") && dir.join("conda.exe").is_file())
        || (leaf.eq_ignore_ascii_case("condabin") && dir.join("conda.bat").is_file())
    {
        dir.parent()
    } else {
        None
    }
}

fn installations(prefixes: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for prefix in prefixes {
        if !prefix.is_absolute() || windows_alias(prefix) {
            continue;
        }
        let Some(root) = base_dir(prefix) else {
            continue;
        };
        if !root.join("python.exe").is_file()
            || !root.join(r"conda-meta\history").is_file()
            || root.join("pyvenv.cfg").exists()
        {
            continue;
        }
        // Canonicalize only the identity key. cmd.exe needs a normal drive
        // path for its working directory, even if a junction was involved.
        let identity = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        if seen.insert(identity.to_string_lossy().to_lowercase()) {
            roots.push(root.to_owned());
        }
    }
    roots
}

fn conda_locations(dirs: impl Iterator<Item = PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut prefixes = Vec::new();
    if let Some(base) = env::var_os("CONDA_PREFIX") {
        prefixes.push(PathBuf::from(base));
    }
    if let Some(exe) = env::var_os("CONDA_EXE")
        && let Some(root) = Path::new(&exe).parent().and_then(Path::parent)
    {
        prefixes.push(root.to_owned());
    }
    if let Some(home) = env::var_os("USERPROFILE") {
        let file = PathBuf::from(home).join(r".conda\environments.txt");
        if let Ok(registry) = fs::read_to_string(file) {
            prefixes.extend(
                registry
                    .lines()
                    .map(str::trim)
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute()),
            );
        }
    }
    for key in ["USERPROFILE", "LOCALAPPDATA", "ProgramData"] {
        if let Some(folder) = env::var_os(key) {
            for sub in ["miniconda3", "anaconda3", "miniforge3"] {
                prefixes.push(Path::new(&folder).join(sub));
            }
        }
    }
    prefixes.extend(dirs.filter_map(|dir| path_installation(&dir).map(Path::to_owned)));
    let roots = installations(&prefixes);
    (prefixes, roots)
}

fn unique_root(roots: &[PathBuf]) -> Result<PathBuf, &'static str> {
    match roots {
        [root] => Ok(root.clone()),
        [] => Err("无法识别 Conda 根目录，请指定安装目录或关闭 Conda。"),
        _ => Err("发现多个 Conda 安装，请在「Conda 根目录」中填写要使用的安装目录。"),
    }
}

fn conda_root(
    prefix: &Path,
    configured: Option<PathBuf>,
    fallback: impl FnOnce() -> Result<PathBuf, &'static str>,
) -> Result<PathBuf, &'static str> {
    if let Some(root) = configured {
        return Ok(root);
    }
    if venv_dir(prefix).is_some()
        || prefix.join("pyvenv.cfg").exists()
        || !prefix.join("conda-meta").is_dir()
    {
        return Err("所选解释器不属于 Conda 环境，请更换解释器或关闭 Conda。");
    }
    if let Some(root) = base_dir(prefix) {
        return Ok(root.to_owned());
    }
    if !prefix.join(r"conda-meta\history").is_file() {
        return Err("无法确认外部 Conda 环境，请检查解释器并指定 Conda 根目录。");
    }
    fallback()
}

/// Probe only known installation paths and their immediate children. Never execute
/// discovered interpreters: opening a project should not run code from its venv.
pub fn discover(cwd: &str) -> Vec<Interpreter> {
    let mut candidates = Vec::new();
    let project = Path::new(cwd);
    if project.is_absolute() {
        for sub in [".venv", "venv"] {
            candidates.push(project.join(sub).join(r"Scripts\python.exe"));
        }
    }
    if let Some(dir) = env::var_os("VIRTUAL_ENV") {
        candidates.push(PathBuf::from(dir).join(r"Scripts\python.exe"));
    }
    let dirs: Vec<_> = search_dirs().collect();
    let (prefixes, roots) = conda_locations(dirs.iter().cloned());
    for prefix in prefixes {
        candidates.push(prefix.join("python.exe"));
    }
    for root in &roots {
        candidates.push(root.join("python.exe"));
        candidates.extend(children(&root.join("envs")).map(|dir| dir.join("python.exe")));
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let programs = PathBuf::from(local).join(r"Programs\Python");
        candidates.push(programs.join(r"Launcher\py.exe"));
        candidates.extend(children(&programs).map(|dir| dir.join("python.exe")));
    }
    if let Some(win) = env::var_os("SystemRoot") {
        candidates.push(PathBuf::from(win).join("py.exe"));
    }
    for dir in dirs {
        for exe in ["python.exe", "python3.exe", "py.exe"] {
            candidates.push(dir.join(exe));
        }
    }
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in candidates {
        if !path.is_absolute()
            || windows_alias(&path)
            || !seen.insert(path.to_string_lossy().to_lowercase())
            || !path.is_file()
        {
            continue;
        }
        let Some(bin) = path.parent() else { continue };
        let mut root_text = String::new();
        let (kind, name) = if path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("py.exe"))
        {
            ("launcher", "Python Launcher".to_owned())
        } else if let Some(venv) = venv_dir(bin) {
            (
                "venv",
                venv.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            )
        } else if bin.join("conda-meta").is_dir() && !bin.join("pyvenv.cfg").exists() {
            let base = conda_root(bin, None, || unique_root(&roots)).ok();
            let name = if base.as_deref() == Some(bin) {
                "base".to_owned()
            } else {
                bin.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            if let Some(root) = base {
                root_text = root.to_string_lossy().into_owned();
            }
            ("conda", name)
        } else {
            (
                "system",
                bin.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        result.push(Interpreter {
            path: path.to_string_lossy().into_owned(),
            kind: kind.into(),
            name,
            conda_root: root_text,
        });
    }
    result
}

fn activate(root: &Path, target: &Path) -> Result<Environment, String> {
    if !root.join(r"condabin\conda.bat").is_file() {
        return Err(format!(
            "{} 中找不到 Conda base，请检查解释器或关闭 Conda 选项。",
            root.display()
        ));
    }
    // CALL reparses its command line. Exclude expansion characters and keep the
    // prefix quoted in a fixed command, separate from script paths and arguments.
    if target
        .to_string_lossy()
        .contains(['%', '!', '^', '"', '\r', '\n'])
        || !target.join("conda-meta").is_dir()
    {
        return Err(format!(
            "Conda 环境路径无效或包含不支持的字符：{}",
            target.display()
        ));
    }
    let windows = env::var_os("SystemRoot").ok_or("找不到 Windows 系统目录")?;
    let guard = crate::compact_job::INHERITANCE.lock().unwrap();
    let mut child = Command::new(PathBuf::from(windows).join(r"System32\cmd.exe"))
        .current_dir(root)
        .env("NEWCMD_CONDA_TARGET", target)
        .args(["/d", "/u", "/v:off", "/c"])
        .raw_arg(r#""call condabin\conda.bat activate "%NEWCMD_CONDA_TARGET%" >nul && set""#)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("无法激活 Conda：{e}"))?;

    drop(guard);
    // Drain the pipe while waiting: an environment can exceed the pipe capacity.
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut data = Vec::new();
        let result = stdout.read_to_end(&mut data).map(|_| data);
        let _ = sender.send(result);
    });
    let deadline = Instant::now() + ACTIVATE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(format!("Conda 激活失败，{status}")),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(40)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match result {
                    Err(e) => format!("无法等待 Conda 激活：{e}"),
                    _ => "Conda 激活超时，请检查 Conda 安装。".into(),
                });
            }
        }
    }
    let data = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "读取 Conda 环境超时")?
        .map_err(|e| format!("读取 Conda 环境失败：{e}"))?;
    let utf16: Vec<_> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let text = String::from_utf16(&utf16).map_err(|_| "Conda 环境编码异常")?;
    let vars: Environment = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| !key.is_empty() && !key.eq_ignore_ascii_case("NEWCMD_CONDA_TARGET"))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    if !vars
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case("CONDA_DEFAULT_ENV") && !value.is_empty())
        || !vars.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case("CONDA_PREFIX")
                && value.eq_ignore_ascii_case(&target.to_string_lossy())
        })
    {
        return Err(format!("Conda 没有激活指定的环境：{}", target.display()));
    }
    Ok(vars)
}

struct Activation {
    root: PathBuf,
    target: PathBuf,
    env: Arc<Mutex<Option<Environment>>>,
}

fn apply_conda(cmd: &mut Command, root: &Path, target: &Path) -> Result<(), String> {
    // Coalesce starts for the same prefix without serializing unrelated environments.
    static CACHE: Mutex<VecDeque<Activation>> = Mutex::new(VecDeque::new());
    let slot = {
        let mut entries = CACHE.lock().map_err(|_| "Conda 环境缓存不可用")?;
        if let Some(index) = entries
            .iter()
            .position(|e| e.root == root && e.target == target)
        {
            let entry = entries.remove(index).unwrap();
            entries.push_front(entry);
        } else {
            entries.push_front(Activation {
                root: root.into(),
                target: target.into(),
                env: Arc::default(),
            });
            entries.truncate(8);
        }
        entries[0].env.clone()
    };
    let mut cached = slot.lock().map_err(|_| "Conda 环境缓存不可用")?;
    if cached.is_none() {
        *cached = Some(activate(root, target)?);
    }
    if let Some(vars) = &*cached {
        // Explicit removals are observable in Command::get_envs when assembling
        // the Unicode environment block for our native launcher.
        for (key, _) in env::vars_os() {
            if !key.is_empty() && !key.to_string_lossy().starts_with('=') {
                cmd.env_remove(key);
            }
        }
        cmd.envs(vars.iter().map(|(key, value)| (key, value)));
    }
    Ok(())
}

fn prepend_pythonpath(cmd: &mut Command, dir: PathBuf) -> Result<(), String> {
    // A removal recorded by Conda is different from an inherited variable.
    let previous = match cmd
        .get_envs()
        .find(|(k, _)| k.eq_ignore_ascii_case("PYTHONPATH"))
    {
        Some((_, value)) => value.map(|v| v.to_owned()),
        None => env::var_os("PYTHONPATH"),
    };
    let mut paths = vec![dir];
    if let Some(value) = previous.filter(|value| !value.is_empty()) {
        paths.extend(env::split_paths(&value));
    }
    cmd.env(
        "PYTHONPATH",
        env::join_paths(paths).map_err(|e| e.to_string())?,
    );
    Ok(())
}

pub fn command(pane: &Pane) -> Result<Command, String> {
    pane.validate_options()?;
    let file = Path::new(&pane.script);
    let cwd = if !pane.cwd.trim().is_empty() {
        PathBuf::from(&pane.cwd)
    } else if pane.module {
        env::current_dir().map_err(|e| format!("无法读取当前目录：{e}"))?
    } else {
        file.parent().ok_or("请先选择 Python 脚本")?.to_owned()
    };
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(format!("工作目录无效：{}", cwd.display()));
    }
    if pane.module {
        if pane.script.split('.').any(|part| {
            part.is_empty()
                || part.starts_with('-')
                || part.contains(['/', '\\'])
                || part.chars().any(char::is_whitespace)
        }) {
            return Err("请填写模块名，例如 package.main".into());
        }
    } else if !cwd.join(file).is_file() {
        return Err(format!("找不到脚本：{}", cwd.join(file).display()));
    }
    let python = resolve_python(&pane.python, &cwd)?;
    let bin = python.parent().ok_or("解释器路径无效")?;
    if pane.prefer_env
        && python
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("py.exe") || n.eq_ignore_ascii_case("pyw.exe"))
    {
        return Err(
            "无法从 Python Launcher 推断依赖目录，请直接选择目标环境的 python.exe。".into(),
        );
    }
    let mut cmd = Command::new(&python);
    if pane.conda {
        let explicit = pane.conda_root.trim().trim_matches('"');
        let root = conda_root(
            bin,
            (!explicit.is_empty()).then(|| cwd.join(explicit)),
            || unique_root(&conda_locations(search_dirs()).1),
        )?;
        apply_conda(&mut cmd, &root, bin)?;
    } else if let Some(venv) = venv_dir(bin) {
        let mut path = vec![bin.to_owned()];
        if let Some(inherited) = env::var_os("PATH") {
            path.extend(env::split_paths(&inherited));
        }
        cmd.env("VIRTUAL_ENV", venv)
            .env_remove("PYTHONHOME")
            .env("PATH", env::join_paths(path).map_err(|e| e.to_string())?);
    }
    if pane
        .env
        .iter()
        .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
    {
        return Err("自定义环境变量名称或内容无效。".into());
    }
    cmd.env("PYTHONIOENCODING", "utf-8").envs(&pane.env);
    if pane.prefer_env {
        let site = venv_dir(bin).unwrap_or(bin).join(r"Lib\site-packages");
        if !site.is_dir() {
            return Err(format!("找不到环境依赖目录：{}", site.display()));
        }
        prepend_pythonpath(&mut cmd, site)?;
    }
    match pane.user_site {
        UserSite::Inherit => {}
        UserSite::Enable => {
            cmd.env_remove("PYTHONNOUSERSITE");
        }
        UserSite::Disable => {
            cmd.env("PYTHONNOUSERSITE", "1");
        }
    }
    // py.exe reads its version selector before any Python switches.
    cmd.current_dir(&cwd)
        .creation_flags(CREATE_NO_WINDOW)
        .args(&pane.python_args)
        .arg("-u");
    if pane.module {
        cmd.arg("-m").arg(&pane.script);
    } else {
        cmd.arg(cwd.join(file));
    }
    cmd.args(&pane.args);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "NewCmd {name} {} {}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn remove_fixture(path: &Path) {
        assert_eq!(path.parent(), Some(env::temp_dir().as_path()));
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("NewCmd ")
        );
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn aliases_and_store_placeholders() {
        for alias in ["python", "py", "python3", "python3.11.exe", "python3.13"] {
            assert!(is_alias(alias));
        }
        for input in [
            "",
            "python.",
            "python.3",
            "python3..11",
            "python.bat",
            r".venv\Scripts\python.exe",
        ] {
            assert!(!is_alias(input));
        }
        assert!(windows_alias(Path::new(
            r"C:\Users\test\AppData\Local\Microsoft\WindowsApps\python.exe"
        )));
        assert!(!windows_alias(Path::new(r"C:\Python312\python.exe")));
    }

    #[test]
    fn old_priority_key_never_reads_or_stages_module_files() {
        let cwd = fixture("old-priority");
        let python = cwd.join("python.exe");
        fs::write(&python, b"").unwrap();
        fs::write(cwd.join("demo.py"), b"").unwrap();
        let pane: Pane = serde_json::from_value(serde_json::json!({
            "python": python, "cwd": cwd, "script": "demo.py",
            "priority_modules": ["does_not_exist"],
            "env": {"PYTHONPATH": "existing-path"}
        }))
        .unwrap();
        let cmd = command(&pane).unwrap();
        let (_, value) = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PYTHONPATH"))
            .unwrap();
        assert_eq!(value.unwrap(), "existing-path");
        assert!(!cwd.join("modules").exists());
        remove_fixture(&cwd);
    }

    #[test]
    fn user_site_and_env_precedence_are_independent() {
        let cwd = fixture("priority");
        let python = cwd.join("python.exe");
        fs::write(&python, b"").unwrap();
        fs::write(cwd.join("py.exe"), b"").unwrap();
        fs::write(cwd.join("demo.py"), b"").unwrap();
        let mut pane = Pane {
            python: python.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            script: "demo.py".into(),
            env: [
                ("PYTHONNOUSERSITE".into(), "custom".into()),
                ("PYTHONPATH".into(), r"D:\shared path;C:\tools".into()),
            ]
            .into(),
            ..Pane::default()
        };
        let user_site = |p: &Pane| {
            command(p)
                .unwrap()
                .get_envs()
                .find(|(k, _)| k.eq_ignore_ascii_case("PYTHONNOUSERSITE"))
                .map(|(_, value)| value.map(|v| v.to_owned()))
        };
        assert_eq!(user_site(&pane), Some(Some("custom".into())));
        pane.user_site = UserSite::Disable;
        assert_eq!(user_site(&pane), Some(Some("1".into())));
        pane.user_site = UserSite::Enable;
        assert_eq!(user_site(&pane), Some(None));
        pane.prefer_env = true;
        assert!(command(&pane).is_err());
        let site = cwd.join(r"Lib\site-packages");
        fs::create_dir_all(&site).unwrap();
        let paths = |cmd: &Command| {
            let path = cmd
                .get_envs()
                .find(|(k, _)| k.eq_ignore_ascii_case("PYTHONPATH"))
                .unwrap()
                .1
                .unwrap();
            env::split_paths(path).collect::<Vec<_>>()
        };
        assert_eq!(
            paths(&command(&pane).unwrap()),
            [site.clone(), r"D:\shared path".into(), r"C:\tools".into()]
        );
        let mut cmd = Command::new(&python);
        cmd.env_remove("PYTHONPATH");
        prepend_pythonpath(&mut cmd, site.clone()).unwrap();
        assert_eq!(paths(&cmd), [site]);
        pane.python = cwd.join("py.exe").to_string_lossy().into_owned();
        assert!(command(&pane).unwrap_err().contains("Launcher"));
        pane.prefer_env = false;
        assert!(command(&pane).is_ok());
        remove_fixture(&cwd);
    }

    #[test]
    fn project_interpreters_and_module_arguments() {
        let cwd = fixture("project");
        let venv = cwd.join(".venv");
        let python = venv.join(r"Scripts\python.exe");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::write(&python, b"").unwrap();
        fs::write(venv.join("pyvenv.cfg"), b"").unwrap();
        for input in [
            "./.venv/Scripts/python.exe",
            ".venv",
            &venv.to_string_lossy(),
        ] {
            assert_eq!(resolve_python(input, &cwd).unwrap(), python);
        }
        let mut pane = Pane {
            python: ".venv".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            module: true,
            script: "demo.app".into(),
            python_args: vec!["-X".into(), "utf8".into()],
            args: vec!["a b".into(), "x&y".into()],
            env: [("DEMO".into(), "中文".into())].into(),
            ..Pane::default()
        };
        let prepared = command(&pane).unwrap();
        assert_eq!(prepared.get_program(), python.as_os_str());
        assert!(
            prepared
                .get_args()
                .eq(["-X", "utf8", "-u", "-m", "demo.app", "a b", "x&y"])
        );
        assert!(
            prepared
                .get_envs()
                .any(|(k, v)| k == "DEMO" && v == Some("中文".as_ref()))
        );
        let list = discover(&pane.cwd);
        assert_eq!(list[0].kind, "venv");
        assert_eq!(Path::new(&list[0].path), python);
        let site = venv.join(r"Lib\site-packages");
        fs::create_dir_all(&site).unwrap();
        pane.prefer_env = true;
        let preferred = command(&pane).unwrap();
        let paths = preferred
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PYTHONPATH"))
            .unwrap()
            .1
            .unwrap();
        assert_eq!(env::split_paths(paths).next(), Some(site));
        pane.prefer_env = false;
        pane.script = "demo..app".into();
        assert!(command(&pane).is_err());
        pane.script = "demo.app".into();
        pane.env.insert("invalid=name".into(), "x".into());
        assert!(command(&pane).is_err());
        remove_fixture(&cwd);
    }

    fn mock_conda(path: &Path, base: bool) {
        fs::create_dir_all(path.join("conda-meta")).unwrap();
        fs::write(path.join(r"conda-meta\history"), []).unwrap();
        fs::write(path.join("python.exe"), []).unwrap();
        if base {
            fs::create_dir_all(path.join("condabin")).unwrap();
            fs::create_dir_all(path.join("Scripts")).unwrap();
            fs::write(path.join(r"condabin\conda.bat"), []).unwrap();
            fs::write(path.join(r"Scripts\conda.exe"), []).unwrap();
        }
    }

    #[test]
    fn external_conda_prefix_uses_one_verified_path_installation() {
        let dir = fixture("external");
        let base = dir.join("base one");
        let external = dir.join(r"projects\independent");
        mock_conda(&base, true);
        mock_conda(&external, false);
        let mut found = Vec::new();
        for sub in ["Scripts", "condabin"] {
            let path = base.join(sub);
            assert_eq!(path_installation(&path), Some(base.as_path()));
            found.push(path_installation(&path).unwrap().to_owned());
        }
        found.push(external.clone());
        let roots = installations(&found);
        assert_eq!(roots.len(), 1);
        assert_eq!(
            conda_root(&external, None, || unique_root(&roots)).unwrap(),
            base
        );
        let other = dir.join("other");
        mock_conda(&other, true);
        found.push(other.clone());
        let roots = installations(&found);
        assert!(
            conda_root(&external, None, || unique_root(&roots))
                .unwrap_err()
                .contains("多个")
        );
        let named = base.join(r"envs\named");
        mock_conda(&named, false);
        assert_eq!(
            conda_root(&named, None, || panic!("unexpected search")).unwrap(),
            base
        );
        assert_eq!(
            conda_root(&named, Some(other.clone()), || panic!("unexpected search")).unwrap(),
            other
        );
        remove_fixture(&dir);
    }

    #[test]
    fn conda_fallback_skips_plain_scripts_venvs_and_incomplete_prefixes() {
        let dir = fixture("not-conda");
        let scripts = dir.join("Scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("conda.exe"), []).unwrap();
        fs::create_dir(dir.join("condabin")).unwrap();
        fs::write(dir.join(r"condabin\conda.bat"), []).unwrap();
        fs::write(dir.join("python.exe"), []).unwrap();
        assert!(installations(std::slice::from_ref(&dir)).is_empty());
        assert!(conda_root(&dir, None, || panic!("unexpected search")).is_err());
        let external = dir.join("incomplete");
        fs::create_dir_all(external.join("conda-meta")).unwrap();
        assert!(conda_root(&external, None, || panic!("unexpected search")).is_err());
        fs::write(dir.join("pyvenv.cfg"), []).unwrap();
        mock_conda(&scripts, false);
        assert!(conda_root(&scripts, None, || panic!("unexpected search")).is_err());
        assert!(unique_root(&[]).is_err());
        remove_fixture(&dir);
    }

    fn test_conda_base() -> PathBuf {
        discover("")
            .into_iter()
            .find(|env| env.kind == "conda" && env.name == "base")
            .map(|env| PathBuf::from(env.conda_root))
            .expect("需要可发现的 Conda base 环境")
    }

    #[test]
    #[ignore = "需要本机 Miniconda"]
    fn named_conda_prefix() {
        let base = test_conda_base();
        let project = fixture("prefix");
        let prefix = project.join(r"envs\trial");
        fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        let vars = activate(&base, &prefix).unwrap();
        assert!(
            vars.iter()
                .any(|(k, v)| k == "CONDA_DEFAULT_ENV" && v == "trial")
        );
        assert!(
            vars.iter()
                .any(|(k, v)| k == "CONDA_PREFIX" && Path::new(v) == prefix)
        );
        fs::create_dir(project.join("condabin")).unwrap();
        fs::write(project.join(r"condabin\conda.bat"), b"").unwrap();
        assert_eq!(base_dir(&prefix), Some(project.as_path()));
        remove_fixture(&project);
    }

    #[test]
    #[ignore = "需要本机 Python 的 venv 模块"]
    fn real_venv_module_and_environment() {
        let cwd = fixture("module");
        let venv = cwd.join(".venv");
        let status = Command::new(resolve_python("python", &cwd).unwrap())
            .args(["-m", "venv", "--without-pip"])
            .arg(&venv)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .unwrap();
        assert!(status.success());
        fs::create_dir(cwd.join("sample")).unwrap();
        fs::write(
            cwd.join(r"sample\entry.py"),
            r#"
import os, sys, pathlib
assert sys.flags.utf8_mode == 1
assert pathlib.Path(os.environ["VIRTUAL_ENV"]) == pathlib.Path(sys.prefix)
assert sys.prefix != sys.base_prefix
assert sys.argv[1:] == ["a & b", "%NOT_EXPANDED%"]
print(os.environ["CUSTOM"])
"#,
        )
        .unwrap();
        let pane = Pane {
            python: ".venv".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            module: true,
            script: "sample.entry".into(),
            python_args: vec!["-X".into(), "utf8".into()],
            args: vec!["a & b".into(), "%NOT_EXPANDED%".into()],
            env: [("CUSTOM".into(), "环境生效".into())].into(),
            ..Pane::default()
        };
        let output = command(&pane).unwrap().output().unwrap();
        remove_fixture(&cwd);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "环境生效");
    }

    #[test]
    #[ignore = "需要本机 Miniconda base"]
    fn conda_imports_and_literal_arguments() {
        let cwd = env::temp_dir().join(format!("NewCmd 中文 & 检查 {}", std::process::id()));
        fs::create_dir_all(&cwd).unwrap();
        // Give this interpreter its own user site. No packages are installed
        // in the user's account and no preinstalled libraries are assumed.
        let python = test_conda_base().join("python.exe");
        let user_base = cwd.join("user");
        let init = Command::new(&python)
            .env("PYTHONUSERBASE", &user_base)
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-S",
                "-c",
                r#"
import os, pathlib, site
dest = pathlib.Path(site.getusersitepackages())
if pathlib.Path(os.environ["PYTHONUSERBASE"]) not in dest.parents:
    raise RuntimeError("unexpected user site")
dest.mkdir(parents=True)
(dest / "newcmd_sample.py").write_text("VALUE = 42")
"#,
            ])
            .status()
            .unwrap();
        assert!(init.success());
        let script = cwd.join("检查 (1).py");
        fs::write(
            &script,
            r#"
import os, sys, site, pathlib
import newcmd_sample
assert newcmd_sample.VALUE == 42
assert os.environ["CONDA_DEFAULT_ENV"] == "base"
assert pathlib.Path(sys.prefix) == pathlib.Path(os.environ["CONDA_PREFIX"])
assert pathlib.Path(newcmd_sample.__file__).parent == pathlib.Path(site.getusersitepackages())
assert pathlib.Path.cwd() == pathlib.Path(__file__).parent
assert sys.argv[1:] == ["a & b", "%PATH%", "中文", "", 'x"y']
print("导入成功")
"#,
        )
        .unwrap();
        let pane = Pane {
            python: python.to_string_lossy().into_owned(),
            env: [(
                "PYTHONUSERBASE".into(),
                user_base.to_string_lossy().into_owned(),
            )]
            .into(),
            script: "检查 (1).py".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            args: ["a & b", "%PATH%", "中文", "", "x\"y"]
                .map(String::from)
                .into(),
            conda: true,
            user_site: UserSite::Enable,
            ..Pane::default()
        };
        let output = command(&pane).unwrap().output().unwrap();
        remove_fixture(&cwd);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "导入成功");
    }
}
