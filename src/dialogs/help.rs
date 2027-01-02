//! Keep the field descriptions local to the modal forms. IDs such as NAME
//! and OPTIONS are reused across dialogs with different meanings.
use super::*;

pub(super) fn for_control(body: &Body<'_>, id: i32, mode: usize) -> Option<&'static str> {
    // Only task forms index TASK_TYPES. The monitor combo has its own order.
    let kind = || task_kind(mode);
    let text = match (body, id) {
        (Body::Tab(_), NAME) => {
            "给这组任务取个易认的名字，例如「日常服务」。改名不影响任务和启动顺序。"
        }
        (Body::Tab(_), OPTIONS) => {
            "选择显示几个窗格。收起的任务继续运行，不参与自动或定时启动，已设的定时停止仍生效。"
        }
        (Body::Tab(_), DELETE_ACTION) => {
            "删除整个标签和其中的任务配置。请先停止该标签的任务。磁盘上的文件会保留。"
        }
        (Body::Tab(None), IDOK) => "新建并切换到这个标签，再为各个空窗格添加任务。",
        (Body::Tab(Some(_)), IDOK) => "保存标签名称和布局。切换布局不会停止任务。",

        (Body::Font(_), OPTIONS) => {
            "调整所有窗格的日志文字大小。字号越大越易读，同一屏能显示的行数越少。"
        }
        (Body::Font(_), GPU_LOGS) => {
            "日志持续刷屏时用显卡绘制，减轻 CPU 负担。若想节省显存或画面异常，可以关闭。"
        }
        (Body::Font(_), HISTORY) => {
            "每个窗格分别保留最近的日志。64 KiB 适合日常使用。调小后旧内容会被移除，重要日志请先复制。"
        }
        (Body::Font(_), MIN_TRAY) => {
            "勾选后，点最小化会把窗口收进任务栏右侧的托盘。任务继续运行，单击托盘图标可恢复。"
        }
        (Body::Font(_), CLOSE_TRAY) => {
            "勾选后，点窗口右上角的 × 会收进托盘，任务继续运行。要完全退出，请右键托盘图标。"
        }
        (Body::Font(_), IDOK) => "将显示、日志和托盘设置应用到整个工作区。无需重启任务。",

        (Body::Task(..), NAME) => "显示在窗格顶部，方便区分任务。留空时使用文件名。",
        (Body::Task(..), MODE) => {
            "选择 Python 脚本、EXE 程序或 BAT/CMD 批处理。程序和批处理无需配置 Python。"
        }
        (Body::Task(..), TARGET | TARGET_LABEL | PICK_TARGET) if kind() == TaskKind::Exe => {
            "选择 .exe 或粘贴程序路径。命令行参数请单独填在「程序参数」中。"
        }
        (Body::Task(..), TARGET | TARGET_LABEL | PICK_TARGET) if kind() == TaskKind::Batch => {
            "选择可信的 .bat 或 .cmd 文件，由系统命令解释器执行。路径中不能包含百分号。"
        }
        (Body::Task(..), TARGET | TARGET_LABEL) => {
            "填写 .py 或 .pyw 文件路径。使用相对路径时，请填写完整的工作目录。"
        }
        (Body::Task(..), PICK_TARGET) => "选择要运行的 .py 或 .pyw 文件。",
        (Body::Task(..), CWD) if !kind().is_python() => {
            "留空使用目标所在目录。相对工作目录以 NewCmd 所在目录为准，相对目标路径从工作目录查找。"
        }
        (Body::Task(..), CWD) => {
            "脚本从这里查找相对路径的文件。建议填项目文件夹的完整路径。脚本路径为绝对路径时，留空会用脚本所在目录。"
        }
        (Body::Task(..), ENVS) => {
            "从本机发现的 Python 环境中选择。选中后会自动填写解释器路径和相关 Conda 设置。找不到时可手动浏览。"
        }
        (Body::Task(..), PYTHON) => {
            "可填 python、py、环境目录或 python.exe 路径。要固定使用某个环境，建议选择该环境的 python.exe。"
        }
        (Body::Task(..), PICK_PYTHON) => {
            "浏览并选择这个项目使用的 python.exe。虚拟环境中通常位于 Scripts 文件夹。"
        }
        (Body::Task(..), CONDA) => {
            "使用 Conda 时勾选，启动前先激活所选环境，让脚本能找到依赖。普通 Python 和 venv 无需勾选。"
        }
        (Body::Task(..), ROOT) => {
            "勾选激活 Conda 后可填。留空自动查找。识别失败时填安装根目录，例如 D:\\miniconda3。"
        }
        (Body::Task(..), USER_SITE) => {
            "控制能否加载当前用户安装的包。通常选「跟随解释器」。禁用可避开版本冲突，也可能让脚本找不到只装在用户目录的包。"
        }
        (Body::Task(..), PRIORITY) => {
            "通常选「Python 默认」。选「整个环境优先」时，所选环境的 site-packages 会排在用户包之前。只对本任务生效。"
        }
        (Body::Task(..), PORTS) => {
            "启动前检查这些 TCP 端口是否空闲。被占用时取消启动。只填本任务需要占用的端口，例如 8080, 8081。留空不检查。"
        }
        (Body::Task(..), CHECK_EXTERNAL) if kind() == TaskKind::Exe => {
            "启动前检查是否已有同名 EXE 运行，防止重复启动。其他目录的同名程序也会被拦截。"
        }
        (Body::Task(..), CHECK_EXTERNAL) if kind() == TaskKind::Batch => {
            "检查同名 BAT 或 CMD 批处理是否正在运行，防止重复启动。可同时设置端口检查。"
        }
        (Body::Task(..), CHECK_EXTERNAL) => {
            "检查已运行的同名脚本。不同目录的 main.py 也会被拦截。若要同时运行，请在两个任务里都取消勾选。"
        }
        (Body::Task(..), ARGS) if kind() == TaskKind::Batch => {
            "传给批处理的参数，每行一个。含空格也无需加引号。参数不能包含百分号或英文双引号。"
        }
        (Body::Task(..), ARGS) => {
            "传给任务的参数。每行一个，例如第一行填 --port，第二行填 8080。含空格的路径占一行，无需加引号。"
        }
        (Body::Task(..), PY_ARGS) => {
            "传给 Python 解释器的选项，放在脚本名前。每行一个，例如分两行填 -X 和 utf8。一般留空。"
        }
        (Body::Task(..), VARIABLES) => {
            "只对这个任务生效，每行填写一个名称和值，例如 APP_MODE=demo。配置文件会明文保存，请勿填写密码或密钥。"
        }
        (Body::Task(..), AUTO_START) => {
            "下次打开 NewCmd 时，自动启动这个任务。收起的窗格会跳过。取消勾选仍可定时或手动启动。"
        }
        (Body::Task(..), START_CONDITIONS) => {
            "分别设置每天或每周定时启动和停止。还可以设置启动前等待的任务、就绪地址和延迟秒数。"
        }
        (Body::Task(..), MONITOR) => {
            "选择任务启动后如何判断运行状态。启动器提前退出时可选进程树、指定 EXE、TCP 端口或 HTTP 接口。"
        }
        (Body::Task(..), DELETE_ACTION) => "清空此窗格的任务设置，磁盘上的文件仍会保留。",
        (Body::Task(_, _, true), IDOK) => {
            "保存时当前进程继续运行。定时停止对当前进程生效，命令和进程监控设置在下次启动时使用。"
        }
        (Body::Task(..), IDOK) => "保存这个窗格的配置。想现在运行，请回到窗格点 ▶。",

        (Body::Monitor(..), MONITOR_MODE | MONITOR) => {
            "主进程退出会清理受管子进程。进程树会等它们退出。停止任务只会结束受管进程，不会杀掉外部程序。"
        }
        (Body::Monitor(..), MONITOR_TARGET) => {
            "指定 EXE 填文件名或完整路径。TCP 填 IP 或 localhost 加端口。HTTP 填只读接口地址，勿含密钥。"
        }
        (Body::Monitor(..), PICK_MONITOR) => {
            "选择要监测的 EXE 文件。若目标由其他程序代为启动，请填写完整路径。"
        }
        (Body::Monitor(..), MONITOR_INTERVAL) => {
            "TCP 和 HTTP 每隔多少秒检查一次，范围 1 到 3600 秒，默认 5 秒。间隔越长，请求越少。"
        }
        (Body::Monitor(..), MONITOR_TIMEOUT) => {
            "启动后等待目标首次出现或可用的时限，范围 1 到 86400 秒，默认 60 秒。超时不会强制停止仍在运行的进程。"
        }
        (Body::Monitor(..), IDOK) => {
            "将监控设置带回任务配置窗口。点「保存」后，下次启动任务时生效。"
        }

        (Body::Startup(..), DEPENDS_ON) => {
            "等待所选任务运行。若上游设置了指定 EXE、TCP 或 HTTP 监控，还会等待目标就绪。可以跨标签选择，不会代为启动上游。"
        }
        (Body::Startup(..), READY_URL) => {
            "填写可重复访问的 HTTP 或 HTTPS 接口。收到 HTTP 200 才继续。留空可跳过接口检查。"
        }
        (Body::Startup(..), READY_JSON_ARRAY) => {
            "先填写就绪地址。勾选后，接口除了返回 HTTP 200，还须返回有效的 JSON 列表，例如 []。普通文本接口请勿勾选。"
        }
        (Body::Startup(..), START_DELAY) => {
            "上游运行且接口就绪后，再等指定秒数。只想延迟启动时，选「无依赖」并留空地址。填 0 表示不延迟。"
        }
        (Body::Startup(..), WAIT_TIMEOUT) => {
            "等待上游和接口就绪的总时限，默认 120 秒，不含额外延迟。超时会取消本次启动，排查后可点 ▶ 重试。"
        }
        (Body::Startup(..), SCHEDULE_MODE) => {
            "每天或每周按本机时间启动。已收起或正在运行的任务会跳过。选「关闭」仅取消定时启动。"
        }
        (Body::Startup(..), SCHEDULE_TIME) => {
            "按本机 24 小时制输入时间，例如 09:00 或 18:30。到点后再按上方的等待条件和延迟启动。"
        }
        (Body::Startup(..), MONDAY..=SUNDAY) => {
            "选择「每周」后，至少勾选一天。例如勾选周一至周五，每周这五天都会在同一时间尝试启动。"
        }
        (Body::Startup(..), STOP_MODE) => {
            "到点停止本窗格管理的进程或取消等待，不结束外部程序。可单独启用，选「关闭」仅取消定时停止。"
        }
        (Body::Startup(..), STOP_TIME) => {
            "按本机 24 小时制输入停止时间，例如 18:00。启动延迟不会推迟停止时间。同一天的启停时间不能相同。"
        }
        (Body::Startup(..), STOP_MONDAY..=STOP_SUNDAY) => {
            "选择「每周」后，至少勾选一个停止日。跨天时按实际停止日选择，例如周五深夜启动，周六凌晨停止，请勾选周六。"
        }
        (Body::Startup(..), CLEAR_CONDITIONS) => {
            "同时清除定时启动、定时停止、等待任务、接口检查和延迟，恢复默认超时。保留随 NewCmd 自动启动开关。"
        }
        (Body::Startup(..), IDOK) => {
            "将启动条件和定时设置带回上一窗口。还需点「保存」才能写入配置文件。"
        }
        (Body::Startup(..), IDCANCEL) => "放弃这次对启动条件和定时的修改，返回任务配置窗口。",
        (_, IDCANCEL) => "关闭此窗口，放弃本次未保存的修改。",
        _ => return None,
    };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_form_has_help_for_its_controls() {
        let cfg = Config::default();
        let tab = &cfg.tabs[0];
        let pane = &tab.panes[0];
        let controls = [
            (Body::Tab(Some(tab)), vec![NAME, OPTIONS, DELETE_ACTION]),
            (
                Body::Font(&cfg),
                vec![OPTIONS, GPU_LOGS, MIN_TRAY, CLOSE_TRAY, HISTORY],
            ),
            (
                Body::Task(pane, &cfg, false),
                vec![
                    NAME,
                    TARGET,
                    TARGET_LABEL,
                    CWD,
                    PYTHON,
                    ENVS,
                    CONDA,
                    USER_SITE,
                    ARGS,
                    PY_ARGS,
                    VARIABLES,
                    ROOT,
                    MODE,
                    PICK_TARGET,
                    PICK_PYTHON,
                    PRIORITY,
                    PORTS,
                    CHECK_EXTERNAL,
                    AUTO_START,
                    START_CONDITIONS,
                    MONITOR,
                    DELETE_ACTION,
                ],
            ),
            (
                Body::Monitor(pane),
                vec![
                    MONITOR_MODE,
                    MONITOR_TARGET,
                    MONITOR_INTERVAL,
                    MONITOR_TIMEOUT,
                    PICK_MONITOR,
                    MONITOR,
                ],
            ),
            (
                Body::Startup(pane, &cfg),
                vec![
                    DEPENDS_ON,
                    READY_URL,
                    READY_JSON_ARRAY,
                    START_DELAY,
                    WAIT_TIMEOUT,
                    SCHEDULE_MODE,
                    SCHEDULE_TIME,
                    MONDAY,
                    SUNDAY,
                    STOP_MODE,
                    STOP_TIME,
                    STOP_MONDAY,
                    STOP_SUNDAY,
                    CLEAR_CONDITIONS,
                ],
            ),
        ];
        for (body, ids) in controls {
            for id in ids.into_iter().chain([IDOK, IDCANCEL]) {
                let tip = for_control(&body, id, 0)
                    .unwrap_or_else(|| panic!("Missing help for control {id}"));
                assert!(!tip.is_empty() && tip.chars().count() <= 65);
            }
        }
    }

    #[test]
    fn native_controls_and_labels_have_registered_tips() {
        let cfg = Config::default();
        let tab = &cfg.tabs[0];
        let mut pane = tab.panes[0].clone();
        pane.script = "demo.py".to_owned();
        let mut exe = pane.clone();
        exe.kind = TaskKind::Exe;
        exe.script = "demo.exe".to_owned();
        let mut batch = pane.clone();
        batch.kind = TaskKind::Batch;
        batch.script = "demo.cmd".to_owned();
        let mut http = pane.clone();
        http.monitor_mode = crate::config::MonitorMode::Http;
        http.monitor_target = "http://127.0.0.1:8080/health".into();
        // Create the same controls without making the dialog visible or modal.
        for body in [
            Body::Tab(None),
            Body::Tab(Some(tab)),
            Body::Font(&cfg),
            Body::Task(&tab.panes[0], &cfg, false),
            Body::Task(&pane, &cfg, false),
            Body::Task(&pane, &cfg, true),
            Body::Task(&exe, &cfg, false),
            Body::Task(&batch, &cfg, false),
            Body::Startup(&pane, &cfg),
            Body::Monitor(&pane),
            Body::Monitor(&http),
        ] {
            let form = Form::new(null_mut(), body);
            let template = Template {
                header: DLGTEMPLATE {
                    style: WS_POPUP
                        | WS_CAPTION
                        | WS_SYSMENU
                        | DS_MODALFRAME as u32
                        | WS_CLIPCHILDREN,
                    cx: 200,
                    cy: 80,
                    ..Default::default()
                },
                menu: 0,
                class: 0,
                title: 0,
            };
            unsafe {
                let hwnd = CreateDialogIndirectParamW(
                    GetModuleHandleW(null()),
                    &template.header,
                    null_mut(),
                    Some(proc),
                    (&raw const form) as isize,
                );
                assert!(!hwnd.is_null());
                assert_eq!(IsWindowVisible(hwnd), 0);
                let mut count = 0;
                let mut child = GetWindow(hwnd, GW_CHILD);
                while !child.is_null() {
                    let raw = GetDlgCtrlID(child);
                    // The static list of keyboard shortcuts has no setting.
                    if raw != LABEL_FOR && GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0
                    {
                        let id = if raw >= LABEL_FOR {
                            raw - LABEL_FOR
                        } else {
                            raw
                        };
                        let text = for_control(&form.body, id, form.mode.get())
                            .unwrap_or_else(|| panic!("Missing help for {raw}"));
                        form.tips
                            .borrow()
                            .as_ref()
                            .unwrap()
                            .verify_field(child, text);
                        count += 1;
                    }
                    child = GetWindow(child, GW_HWNDNEXT);
                }
                assert!(count >= 6);
                println!("Verified {count} fields and labels on a hidden form");
                DestroyWindow(hwnd);
                assert!(form.tips.borrow().is_none());
            }
        }
    }
}
