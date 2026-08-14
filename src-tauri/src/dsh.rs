use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::logger::Logger;

pub const DSH_HOST: &str = "127.0.0.1";
pub const DSH_PORT: u16 = 3080;
pub const DSH_URL: &str = "http://127.0.0.1:3080/";

/// Make a console-subsystem child process run without popping up a console
/// window when the parent is a GUI application.
#[cfg(windows)]
pub(crate) fn silent(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn silent(_cmd: &mut Command) {}

#[derive(Clone)]
pub struct NodeRuntime {
    pub exe: PathBuf,
    pub npm_cli: PathBuf,
}

fn app_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DSHDesktop")
}

fn runtime_dir() -> PathBuf {
    app_dir().join("runtime")
}

pub fn version_ok(v: &str) -> bool {
    let mut it = v.split('.');
    let Some(major) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let minor = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    major >= 24 || (major == 22 && minor >= 19)
}

fn node_version(exe: &Path) -> Result<String, String> {
    let mut cmd = Command::new(exe);
    cmd.arg("-p").arg("process.versions.node");
    silent(&mut cmd);
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("node exited with {}", out.status));
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() {
        Err("node returned an empty version".into())
    } else {
        Ok(v)
    }
}

/// Windows distributions ship npm next to `node.exe`; macOS/Linux ones keep the
/// executable in `bin/` and the modules in `../lib/node_modules`.
fn npm_cli_for(node_exe: &Path) -> Option<PathBuf> {
    let base = node_exe.parent()?;
    let mut roots = vec![base.join("node_modules")];
    if let Some(prefix) = base.parent() {
        roots.push(prefix.join("lib").join("node_modules"));
    }
    roots
        .into_iter()
        .map(|root| root.join("npm").join("bin").join("npm-cli.js"))
        .find(|p| p.is_file())
}

#[cfg(windows)]
fn node_exe_name() -> &'static str {
    "node.exe"
}

#[cfg(not(windows))]
fn node_exe_name() -> &'static str {
    "node"
}

/// Path to `node` inside an unpacked distribution. Windows archives keep it at
/// the root, macOS/Linux tarballs put it under `bin/`.
fn dist_node_exe(root: &Path) -> PathBuf {
    if cfg!(windows) {
        root.join(node_exe_name())
    } else {
        root.join("bin").join(node_exe_name())
    }
}

/// Numeric components of a directory name like `v24.11.0`, so version
/// directories sort by value instead of lexically (`v9` before `v24`).
fn version_key(name: &str) -> Vec<u32> {
    name.trim_start_matches('v')
        .split('.')
        .map(|s| s.parse::<u32>().unwrap_or(0))
        .collect()
}

/// `bin` directories under a version-manager root such as
/// `~/.nvm/versions/node`, newest version first.
fn version_manager_bins(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
        .flatten()
        .map(|e| (version_key(&e.file_name().to_string_lossy()), e.path()))
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions
        .into_iter()
        // nvm keeps the binary in `<version>/bin`, fnm in
        // `<version>/installation/bin`.
        .flat_map(|(_, p)| [p.join("bin"), p.join("installation").join("bin")])
        .collect()
}

/// Locations to search beyond PATH. A desktop-launched app on macOS/Linux only
/// inherits launchd's minimal PATH (`/usr/bin:/bin:/usr/sbin:/sbin`), so
/// Homebrew, nvm, fnm and Volta installs are invisible without an explicit
/// lookup. Paths that do not apply to the running platform simply miss.
fn fallback_node_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".volta").join("bin"));
        for root in [
            home.join(".nvm").join("versions").join("node"),
            home.join(".local").join("share").join("fnm").join("node-versions"),
            home.join("Library")
                .join("Application Support")
                .join("fnm")
                .join("node-versions"),
        ] {
            dirs.extend(version_manager_bins(&root));
        }
    }
    dirs
}

/// Every Node executable worth probing, in priority order. Only the caller can
/// tell which one satisfies the version requirement, so all of them are
/// returned rather than just the first found.
fn find_system_nodes() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut exes: Vec<PathBuf> = Vec::new();

    // An explicit override wins, and may name either the binary or its dir.
    if let Ok(p) = std::env::var("DSH_NODE_PATH") {
        let p = PathBuf::from(p);
        if p.is_file() {
            exes.push(p);
        } else {
            dirs.push(p);
        }
    }
    if let Ok(paths) = std::env::var("PATH") {
        dirs.extend(std::env::split_paths(&paths));
    }
    dirs.extend(fallback_node_dirs());

    for dir in dirs {
        let exe = dir.join(node_exe_name());
        if exe.is_file() && !exes.contains(&exe) {
            exes.push(exe);
        }
    }
    exes
}

pub fn provision(logger: &Logger, progress: &dyn Fn(&str)) -> Result<NodeRuntime, String> {
    let managed_exe = dist_node_exe(&runtime_dir().join("node"));
    if managed_exe.is_file() {
        let mut last_err = String::new();
        for attempt in 0..3 {
            match node_version(&managed_exe) {
                Ok(v) => {
                    if version_ok(&v) {
                        logger.log("info", &format!("using managed node {v}"));
                        if let Some(npm) = npm_cli_for(&managed_exe) {
                            return Ok(NodeRuntime {
                                exe: managed_exe,
                                npm_cli: npm,
                            });
                        }
                        logger.log(
                            "warn",
                            "managed node is valid but npm-cli.js is missing; re-provisioning",
                        );
                    } else {
                        logger.log(
                            "warn",
                            &format!("managed node {v} does not meet the version requirement"),
                        );
                    }
                    break;
                }
                Err(e) => {
                    last_err = e;
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(300));
                    }
                }
            }
        }
        if !last_err.is_empty() {
            logger.log(
                "warn",
                &format!("managed node probe failed ({last_err}), falling back"),
            );
        }
    } else {
        logger.log("info", "no managed node found");
    }

    for exe in find_system_nodes() {
        match node_version(&exe) {
            Ok(v) if version_ok(&v) => match npm_cli_for(&exe) {
                Some(npm) => {
                    logger.log("info", &format!("using system node {v} at {}", exe.display()));
                    return Ok(NodeRuntime { exe, npm_cli: npm });
                }
                None => logger.log(
                    "warn",
                    &format!("system node {v} at {} has no npm-cli.js", exe.display()),
                ),
            },
            Ok(v) => logger.log(
                "info",
                &format!(
                    "system node {v} at {} does not meet the version requirement",
                    exe.display()
                ),
            ),
            Err(e) => logger.log(
                "warn",
                &format!("system node probe failed at {}: {e}", exe.display()),
            ),
        }
    }

    download_node(logger, progress)
}

fn download_node(logger: &Logger, progress: &dyn Fn(&str)) -> Result<NodeRuntime, String> {
    progress("正在获取 Node.js 版本列表…");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .build();
    let body = agent
        .get("https://nodejs.org/dist/index.json")
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    let list: Vec<Value> =
        serde_json::from_str(&body).map_err(|e| format!("解析版本列表失败: {e}"))?;

    let version = list
        .iter()
        .filter_map(|v| v.get("version").and_then(|x| x.as_str()))
        .find(|v| v.starts_with("v24"))
        .or_else(|| {
            list.iter()
                .filter_map(|v| v.get("version").and_then(|x| x.as_str()))
                .find(|v| v.starts_with("v22") && version_ok(v.trim_start_matches('v')))
        })
        .ok_or("未找到可用的 Node.js 版本")?
        .to_string();
    let ver = version.trim_start_matches('v');
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    #[cfg(target_os = "windows")]
    let (dirname, archive_name) = (
        format!("node-v{ver}-win-{arch}"),
        format!("node-v{ver}-win-{arch}.zip"),
    );
    #[cfg(target_os = "macos")]
    let (dirname, archive_name) = (
        format!("node-v{ver}-darwin-{arch}"),
        format!("node-v{ver}-darwin-{arch}.tar.gz"),
    );
    #[cfg(target_os = "linux")]
    let (dirname, archive_name) = (
        format!("node-v{ver}-linux-{arch}"),
        format!("node-v{ver}-linux-{arch}.tar.xz"),
    );
    let zip = runtime_dir().join(&archive_name);
    let url = format!("https://nodejs.org/dist/v{ver}/{archive_name}");

    fs::create_dir_all(runtime_dir()).map_err(|e| e.to_string())?;
    logger.log("info", &format!("downloading {url}"));
    let resp = agent.get(&url).call().map_err(|e| e.to_string())?;
    let total = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok());
    let mut reader = resp.into_reader();
    let mut file = fs::File::create(&zip).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    let mut last_pct: u32 = 0;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if let Some(total) = total {
            let pct = ((done * 100) / total.max(1)) as u32;
            if pct / 5 != last_pct / 5 {
                last_pct = pct;
                progress(&format!("下载 Node {ver}… {pct}%"));
            }
        }
    }
    drop(file);

    let extract = runtime_dir().join("tmp-extract");
    let _ = fs::remove_dir_all(&extract);
    fs::create_dir_all(&extract).map_err(|e| e.to_string())?;
    progress(&format!("解压 Node {ver}…"));
    let mut tar = Command::new("tar");
    tar.arg("-xf").arg(&zip).arg("-C").arg(&extract);
    silent(&mut tar);
    let mut ok = tar.status().map(|s| s.success()).unwrap_or(false);
    #[cfg(target_os = "windows")]
    if !ok {
        let mut ps = Command::new("powershell.exe");
        ps.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                    zip.display(),
                    extract.display()
                ),
            ]);
        silent(&mut ps);
        ok = ps.status().map(|s| s.success()).unwrap_or(false);
    }
    if !ok {
        return Err("解压 Node 运行时失败".into());
    }

    let node_dir = runtime_dir().join("node");
    let _ = fs::remove_dir_all(&node_dir);
    fs::rename(extract.join(&dirname), &node_dir)
        .map_err(|e| format!("移动解压目录失败: {e}"))?;
    let _ = fs::remove_file(&zip);
    let _ = fs::remove_dir_all(&extract);

    let exe = dist_node_exe(&node_dir);
    if !exe.is_file() {
        return Err(format!("Node 运行时文件不完整：缺少 {}", exe.display()));
    }
    let npm = npm_cli_for(&exe).ok_or("Node 运行时缺少 npm-cli.js")?;
    logger.log("info", &format!("node provisioned at {}", exe.display()));
    Ok(NodeRuntime {
        exe,
        npm_cli: npm,
    })
}

pub fn install(
    node: &NodeRuntime,
    logger: &Logger,
    progress: &dyn Fn(&str),
) -> Result<PathBuf, String> {
    let prefix = app_dir().join("dsh");
    if prefix
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("package.json")
        .is_file()
    {
        logger.log("info", "dsh already installed");
        return Ok(prefix);
    }
    fs::create_dir_all(&prefix).map_err(|e| e.to_string())?;
    progress("正在下载 DeepSeek Harness（首次安装需要几分钟）…");
    logger.log("info", "installing @deepseek-ai/dsh");

    let mut cmd = Command::new(&node.exe);
    cmd.arg(&node.npm_cli)
        .args(["install", "--prefix"])
        .arg(&prefix)
        .args([
            "@deepseek-ai/dsh@latest",
            "--no-audit",
            "--no-fund",
            "--loglevel=error",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    silent(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;

    let tail = Arc::new(Mutex::new(Vec::<String>::new()));
    if let Some(stream) = child.stdout.take() {
        let logger = logger.clone();
        let tail = tail.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                logger.log("npm", &line);
                let mut v = tail.lock().unwrap();
                v.push(line);
                if v.len() > 20 {
                    v.remove(0);
                }
            }
        });
    }
    if let Some(stream) = child.stderr.take() {
        let logger = logger.clone();
        let tail = tail.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                logger.log("npm", &line);
                let mut v = tail.lock().unwrap();
                v.push(line);
                if v.len() > 20 {
                    v.remove(0);
                }
            }
        });
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        let t = tail.lock().unwrap().join("\n");
        return Err(if t.is_empty() {
            "npm install 失败，请查看日志".into()
        } else {
            t
        });
    }
    Ok(prefix)
}

pub fn dsh_script(prefix: &Path) -> Result<PathBuf, String> {
    let pkg_path = prefix
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("package.json");
    let text = fs::read_to_string(&pkg_path).map_err(|e| e.to_string())?;
    let pkg: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let bin = pkg.get("bin").ok_or("dsh package.json 缺少 bin 字段")?;
    let rel = match bin {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("dsh")
            .and_then(|v| v.as_str())
            .or_else(|| map.values().next().and_then(|v| v.as_str()))
            .ok_or("无法确定 dsh bin 入口")?
            .to_string(),
        _ => return Err("无法确定 dsh bin 入口".into()),
    };
    let path = pkg_path.parent().unwrap().join(&rel);
    if path.exists() {
        Ok(path)
    } else {
        Err(format!("dsh 入口不存在: {}", path.display()))
    }
}

pub fn spawn(node: &NodeRuntime, script: &Path, logger: &Logger) -> std::io::Result<Child> {
    let old_path = std::env::var("PATH").unwrap_or_default();
    let node_dir = node.exe.parent().unwrap_or(Path::new("."));
    let mut cmd = Command::new(&node.exe);
    cmd.arg(script)
        .arg("web")
        .env(
            "PATH",
            format!(
                "{}{}{}",
                node_dir.display(),
                if cfg!(windows) { ";" } else { ":" },
                old_path
            ),
        )
        .current_dir(dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    silent(&mut cmd);
    let mut child = cmd.spawn()?;
    if let Some(stream) = child.stdout.take() {
        let logger = logger.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                logger.log("dsh", &line);
            }
        });
    }
    if let Some(stream) = child.stderr.take() {
        let logger = logger.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                logger.log("dsh", &line);
            }
        });
    }
    Ok(child)
}

pub fn port_in_use() -> bool {
    can_reach_dsh()
}

pub fn wait_ready(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if can_reach_dsh() {
            return true;
        }
        thread::sleep(Duration::from_millis(250));
    }
    false
}

fn can_reach_dsh() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], DSH_PORT));
    TcpStream::connect_timeout(&addr, Duration::from_millis(800)).is_ok()
}

pub fn kill_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn kill_pid(pid: u32) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        silent(&mut cmd);
        let _ = cmd.status();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut cmd = Command::new("kill");
        cmd.arg(pid.to_string());
        silent(&mut cmd);
        let _ = cmd.status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("failed to create temp dir");
        root
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).expect("failed to create parent dir");
        fs::write(path, "").expect("failed to write file");
    }

    #[test]
    fn version_gate_accepts_only_supported_releases() {
        assert!(version_ok("24.19.0"));
        assert!(version_ok("22.19.0"));
        assert!(!version_ok("22.18.9"));
        // Odd-numbered releases never become LTS, so they are not accepted.
        assert!(!version_ok("23.11.0"));
        assert!(!version_ok("18.20.4"));
        assert!(!version_ok("not-a-version"));
    }

    /// Guards the layout bug this module got wrong: macOS/Linux tarballs keep
    /// npm under `lib/node_modules`, not beside the executable the way Windows
    /// archives do.
    #[test]
    fn npm_cli_resolves_in_both_distribution_layouts() {
        let root = temp_root("dsh-npm-layout");

        let posix_exe = root.join("posix").join("bin").join("node");
        let posix_npm = root
            .join("posix")
            .join("lib")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        touch(&posix_exe);
        touch(&posix_npm);
        assert_eq!(npm_cli_for(&posix_exe), Some(posix_npm));

        let win_exe = root.join("win").join("node.exe");
        let win_npm = root
            .join("win")
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npm-cli.js");
        touch(&win_exe);
        touch(&win_npm);
        assert_eq!(npm_cli_for(&win_exe), Some(win_npm));

        let bare_exe = root.join("bare").join("bin").join("node");
        touch(&bare_exe);
        assert_eq!(npm_cli_for(&bare_exe), None);

        let _ = fs::remove_dir_all(&root);
    }

    /// Version directories must be ordered numerically: sorting them as text
    /// would hand back v16 before v24 and trigger a needless download.
    #[test]
    fn version_manager_bins_are_newest_first() {
        let root = temp_root("dsh-version-order");
        for v in ["v16.19.0", "v22.7.0", "v24.11.0"] {
            fs::create_dir_all(root.join(v).join("bin")).expect("failed to create version dir");
        }

        let bins = version_manager_bins(&root);
        assert_eq!(bins.first(), Some(&root.join("v24.11.0").join("bin")));
        assert!(bins.contains(&root.join("v22.7.0").join("bin")));

        let _ = fs::remove_dir_all(&root);
    }
}
