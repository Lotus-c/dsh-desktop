mod events;
mod dsh;
mod logger;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

use dsh::{DSH_HOST, DSH_PORT, DSH_URL};
use logger::Logger;

pub struct AppState {
    pub logger: Logger,
    pub child_pid: Mutex<Option<u32>>,
    pub quitting: AtomicBool,
    pub muted: AtomicBool,
    pub first_close_hint: AtomicBool,
    pub events_started: AtomicBool,
    pub notified_approvals: Mutex<HashSet<String>>,
    pub retry_tx: Mutex<Option<Sender<()>>>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .setup(setup)
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let state = app.state::<AppState>();
                if state.quitting.load(Ordering::SeqCst) {
                    return;
                }
                api.prevent_close();
                let _ = window.hide();
                if !state.first_close_hint.swap(true, Ordering::SeqCst) {
                    notify(
                        app,
                        "DSH Desktop",
                        "已最小化到系统托盘，DeepSeek Harness 继续在后台运行。点击托盘图标可恢复窗口。",
                    );
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    let logger = Logger::new(data_dir.join("logs").join("dsh-desktop.log"));
    logger.log("info", "DSH Desktop starting");

    app.manage(AppState {
        logger: logger.clone(),
        child_pid: Mutex::new(None),
        quitting: AtomicBool::new(false),
        muted: AtomicBool::new(false),
        first_close_hint: AtomicBool::new(false),
        events_started: AtomicBool::new(false),
        notified_approvals: Mutex::new(HashSet::new()),
        retry_tx: Mutex::new(None),
    });
    logger.log("info", "state managed");

    const SHORTCUT_CANDIDATES: [&str; 4] =
        ["Ctrl+Alt+Space", "Ctrl+Alt+D", "Ctrl+Alt+H", "Alt+Shift+D"];
    let mut registered_shortcut: Option<String> = None;
    for candidate in SHORTCUT_CANDIDATES {
        match app.global_shortcut().on_shortcut(candidate, |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                summon_main(app);
            }
        }) {
            Ok(()) => {
                registered_shortcut = Some(candidate.to_string());
                break;
            }
            Err(e) => {
                logger.log("warn", &format!("shortcut {candidate} unavailable: {e}"));
            }
        }
    }
    if let Some(shortcut) = &registered_shortcut {
        logger.log("info", &format!("global shortcut registered: {shortcut}"));
    }

    let nav_handle = app.handle().clone();
    let popup_handle = app.handle().clone();

    let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("DSH Desktop")
        .inner_size(1280.0, 800.0)
        .min_inner_size(980.0, 640.0)
        .center()
        .on_navigation(move |url| {
            if is_internal_url(&url) {
                return true;
            }
            if url.scheme() == "http" || url.scheme() == "https" {
                let target = url.to_string();
                let handle = nav_handle.clone();
                std::thread::spawn(move || {
                    let _ = handle.opener().open_url(target, None::<&str>);
                });
            }
            false
        })
        .on_new_window(move |url, _features| {
            if is_internal_url(&url) {
                return NewWindowResponse::Deny;
            }
            if url.scheme() == "http" || url.scheme() == "https" {
                let target = url.to_string();
                let handle = popup_handle.clone();
                std::thread::spawn(move || {
                    let _ = handle.opener().open_url(target, None::<&str>);
                });
            }
            NewWindowResponse::Deny
        })
        .on_download(|webview, event| handle_download(webview.app_handle(), event))
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        })
        .build()?;
    let _ = window;

    build_tray(app, registered_shortcut.as_deref())?;
    start_lifecycle(app.handle().clone());
    Ok(())
}

fn is_internal_url(url: &tauri::Url) -> bool {
    if url.scheme() == "tauri" {
        return true;
    }
    matches!(
        url.host_str(),
        Some("127.0.0.1") | Some("localhost") | Some("tauri.localhost")
    )
}

fn build_tray(app: &tauri::App, shortcut_label: Option<&str>) -> tauri::Result<()> {
    let show_text = match shortcut_label {
        Some(label) => format!("显示主窗口（{label}）"),
        None => "显示主窗口".to_string(),
    };
    let show = MenuItem::with_id(app, "show", show_text, true, None::<&str>)?;
    let mute = CheckMenuItem::with_id(app, "mute", "通知免打扰", true, false, None::<&str>)?;
    let log = MenuItem::with_id(app, "log", "打开日志", true, None::<&str>)?;
    let restart = MenuItem::with_id(app, "restart", "重试启动", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&show, &sep1, &mute, &log, &restart, &sep2, &quit_item],
    )?;

    let mute_clone = mute.clone();
    TrayIconBuilder::with_id("main-tray")
        .icon(tray_icon_image())
        .tooltip("DSH Desktop")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().0.as_str() {
            "show" => show_main(app),
            "mute" => {
                let state = app.state::<AppState>();
                let next = !state.muted.load(Ordering::SeqCst);
                state.muted.store(next, Ordering::SeqCst);
                let _ = mute_clone.set_checked(next);
            }
            "log" => {
                let path = app.state::<AppState>().logger.path();
                let _ = app.opener().reveal_item_in_dir(path);
            }
            "restart" => request_restart(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } => restore_main(tray.app_handle()),
            TrayIconEvent::DoubleClick { .. } => show_main(tray.app_handle()),
            _ => {}
        })
        .build(app)?;
    Ok(())
}

fn tray_icon_image() -> Image<'static> {
    #[cfg(target_os = "windows")]
    {
        if taskbar_is_dark() {
            Image::from_bytes(include_bytes!("../icons/tray/tray-light-32.png"))
                .expect("invalid tray icon")
        } else {
            Image::from_bytes(include_bytes!("../icons/tray/tray-dark-32.png"))
                .expect("invalid tray icon")
        }
    }
    #[cfg(target_os = "macos")]
    {
        Image::from_bytes(include_bytes!("../icons/tray/trayTemplate.png"))
            .expect("invalid tray icon")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Image::from_bytes(include_bytes!("../icons/tray/tray-light-32.png"))
            .expect("invalid tray icon")
    }
}

#[cfg(target_os = "windows")]
fn taskbar_is_dark() -> bool {
    let mut cmd = std::process::Command::new("reg");
    cmd.args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "AppsUseLightTheme",
        ]);
    dsh::silent(&mut cmd);
    let out = cmd.output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains("0x0"),
        Err(_) => false,
    }
}

fn handle_download(app: &AppHandle, event: DownloadEvent<'_>) -> bool {
    match event {
        DownloadEvent::Requested { url, destination } => {
            match download_target(app, &url) {
                Ok(path) => {
                    app.state::<AppState>()
                        .logger
                        .log("info", &format!("download requested: {url} -> {}", path.display()));
                    *destination = path;
                }
                Err(e) => app
                    .state::<AppState>()
                    .logger
                    .log("error", &format!("failed to resolve download path: {e}")),
            }
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            let name = path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| url.to_string());
            if success {
                notify(app, "下载完成", &name);
            } else {
                notify(app, "下载失败", &format!("{name} 下载未完成"));
            }
            true
        }
        _ => true,
    }
}

fn download_target(app: &AppHandle, url: &tauri::Url) -> Result<PathBuf, String> {
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let name = url
        .path_segments()
        .and_then(|s| s.last())
        .filter(|n| !n.is_empty())
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("download-{}", unix_ts()));
    let mut path = dir.join(&name);
    if path.exists() {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let ext = path
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        for i in 1..1000 {
            let candidate = dir.join(format!("{stem} ({i}){ext}"));
            if !candidate.exists() {
                path = candidate;
                break;
            }
        }
    }
    Ok(path)
}

fn notify(app: &AppHandle, title: &str, body: &str) {
    let state = app.state::<AppState>();
    if state.muted.load(Ordering::SeqCst) {
        return;
    }
    let _ = app.notification().builder().title(title).body(body).show();
}

fn emit_status(app: &AppHandle, stage: &str, detail: &str) {
    let _ = app.emit_to(
        "main",
        "dsh-status",
        serde_json::json!({ "stage": stage, "detail": detail }),
    );
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn restore_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let minimized = w.is_minimized().unwrap_or(false);
        let visible = w.is_visible().unwrap_or(false);
        if minimized || !visible {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }
}

fn summon_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let visible = w.is_visible().unwrap_or(false);
        let focused = w.is_focused().unwrap_or(false);
        if visible && focused {
            let _ = w.hide();
        } else {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }
}

fn window_active(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .map(|w| w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false))
        .unwrap_or(false)
}

fn start_events_watcher(app: AppHandle) {
    std::thread::spawn(move || {
        loop {
            if app.state::<AppState>().quitting.load(Ordering::SeqCst) {
                break;
            }
            match events::connect(DSH_HOST, DSH_PORT, "/api/events.mux") {
                Ok(mut connection) => {
                    app.state::<AppState>()
                        .logger
                        .log("info", "dsh events watcher connected");
                    loop {
                        match connection.next_message() {
                            Ok(Some(text)) => {
                                if let Ok(frame) =
                                    serde_json::from_str::<serde_json::Value>(&text)
                                {
                                    handle_event_frame(&app, &frame);
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    app.state::<AppState>()
                        .logger
                        .log("info", "dsh events watcher disconnected");
                }
                Err(_) => {}
            }
            if app.state::<AppState>().quitting.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

fn handle_event_frame(app: &AppHandle, frame: &serde_json::Value) {
    let method = frame
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or_default();
    let payload = frame.get("payload").unwrap_or(&serde_json::Value::Null);
    match method {
        "approval/requested" => {
            if window_active(app) {
                return;
            }
            let id = payload
                .get("approvalId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let state = app.state::<AppState>();
            {
                let mut seen = state.notified_approvals.lock().unwrap();
                if seen.len() > 512 {
                    seen.clear();
                }
                if !seen.insert(id) {
                    return;
                }
            }
            let tool = payload
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or("工具");
            let body = match payload
                .get("reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                Some(reason) => format!("请求批准执行「{tool}」：{reason}"),
                None => format!("请求批准执行「{tool}」"),
            };
            notify(app, "待审批", &body);
        }
        "question/requested" => {
            if window_active(app) {
                return;
            }
            let questions = payload
                .get("questions")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if questions.is_empty() {
                return;
            }
            let first = questions[0]
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("有新的问题需要你回答");
            let more = if questions.len() > 1 {
                format!("（共 {} 个问题）", questions.len())
            } else {
                String::new()
            };
            notify(app, "新提问", &format!("{first}{more}"));
        }
        _ => {}
    }
}

fn request_restart(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Some(tx) = state.retry_tx.lock().unwrap().as_ref() {
        let _ = tx.send(());
    }
    show_main(app);
}

fn quit(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    let logger = state.logger.clone();
    logger.log("info", "quit requested");
    let pid = *state.child_pid.lock().unwrap();
    *state.child_pid.lock().unwrap() = None;
    if let Some(pid) = pid {
        std::thread::spawn(move || {
            dsh::kill_pid(pid);
        });
    }
    let _ = app.save_window_state(StateFlags::all());
    logger.log("info", "window state saved, exiting");
    app.exit(0);
}

fn start_lifecycle(app: AppHandle) {
    let (tx, rx) = mpsc::channel::<()>();
    {
        let state = app.state::<AppState>();
        *state.retry_tx.lock().unwrap() = Some(tx.clone());
    }
    let _ = tx.send(());
    std::thread::spawn(move || {
        while !app.state::<AppState>().quitting.load(Ordering::SeqCst) {
            if rx.recv().is_err() {
                break;
            }
            run_attempt(app.clone());
            while rx.try_recv().is_ok() {}
        }
    });
}

fn run_attempt(app: AppHandle) {
    let state = app.state::<AppState>();
    let logger = state.logger.clone();

    emit_status(&app, "checking-node", "正在检查 Node.js 运行时…");
    let progress = |msg: &str| emit_status(&app, "progress", msg);

    let node = match dsh::provision(&logger, &progress) {
        Ok(n) => n,
        Err(e) => {
            fail(&app, &logger, &format!("Node.js 准备失败：{e}"));
            return;
        }
    };

    emit_status(&app, "installing-dsh", "正在准备 DeepSeek Harness…");
    let prefix = match dsh::install(&node, &logger, &progress) {
        Ok(p) => p,
        Err(e) => {
            fail(&app, &logger, &format!("安装 DeepSeek Harness 失败：{e}"));
            return;
        }
    };
    let script = match dsh::dsh_script(&prefix) {
        Ok(s) => s,
        Err(e) => {
            fail(&app, &logger, &e);
            return;
        }
    };

    emit_status(&app, "starting", "正在启动 DeepSeek Harness（127.0.0.1:3080）…");
    let mut child = if dsh::port_in_use() {
        logger.log("info", "port 3080 already serving, attaching to existing instance");
        None
    } else {
        match dsh::spawn(&node, &script, &logger) {
            Ok(c) => {
                *state.child_pid.lock().unwrap() = Some(c.id());
                Some(c)
            }
            Err(e) => {
                fail(&app, &logger, &format!("启动失败：{e}"));
                return;
            }
        }
    };

    if !dsh::wait_ready(Duration::from_secs(120)) {
        fail(&app, &logger, "服务启动超时，3080 端口未能就绪");
        if let Some(mut c) = child {
            dsh::kill_tree(&mut c);
        }
        *state.child_pid.lock().unwrap() = None;
        return;
    }

    logger.log("info", "dsh ready");
    emit_status(&app, "ready", "已就绪");
    if !state.events_started.swap(true, Ordering::SeqCst) {
        start_events_watcher(app.clone());
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.navigate(DSH_URL.parse().unwrap());
    }

    let mut restarts = 0u32;
    let attached = child.is_none();
    while !app.state::<AppState>().quitting.load(Ordering::SeqCst) {
        if attached {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let exited = match child.as_mut() {
            Some(c) => {
                let status = c.wait();
                logger.log("warn", &format!("dsh exited: {status:?}"));
                true
            }
            None => false,
        };
        *state.child_pid.lock().unwrap() = None;
        if !exited {
            break;
        }
        if restarts >= 3 {
            fail(&app, &logger, "DeepSeek Harness 已多次异常退出，可通过托盘菜单重试。");
            break;
        }
        restarts += 1;
        emit_status(
            &app,
            "restarting",
            &format!("服务异常退出，正在进行第 {restarts} 次重启…"),
        );
        std::thread::sleep(Duration::from_secs(2 * u64::from(restarts)));
        if app.state::<AppState>().quitting.load(Ordering::SeqCst) {
            break;
        }
        match dsh::spawn(&node, &script, &logger) {
            Ok(c) => {
                *state.child_pid.lock().unwrap() = Some(c.id());
                child = Some(c);
            }
            Err(e) => {
                fail(&app, &logger, &format!("重启失败：{e}"));
                break;
            }
        }
        if !dsh::wait_ready(Duration::from_secs(120)) {
            fail(&app, &logger, "重启超时，3080 端口未能就绪");
            break;
        }
        emit_status(&app, "ready", "已恢复");
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.navigate(DSH_URL.parse().unwrap());
        }
    }

    if let Some(mut c) = child {
        dsh::kill_tree(&mut c);
    }
    *state.child_pid.lock().unwrap() = None;
}

fn fail(app: &AppHandle, logger: &Logger, message: &str) {
    logger.log("error", message);
    emit_status(app, "error", message);
    notify(app, "DSH Desktop 启动失败", message);
}

fn unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
