//! The bundled OpenCode server: an Alpine rootfs and the official `opencode` binary, run on
//! 127.0.0.1 through proot.
//!
//! An Android app cannot execute a Linux binary from its own data directory (SELinux forbids
//! `exec` on `app_data_file`), and `opencode` is a Bun binary built against musl anyway. `proot`
//! solves both: it is packaged as a native library, so the installer extracts it somewhere the
//! app may execute, and it maps the guest binaries (`opencode`, `sh`, `git`) instead of exec'ing
//! them, emulating the missing root and the musl loader.
//!
//! Everything lives under `files/opencode`:
//!
//! ```text
//! rootfs/            alpine + git + gcompat + usr/local/bin/opencode
//! proot/             proot's bionic deps (libtalloc, libandroid-shmem) + tmp/
//! home/              guest /root: config, auth, API keys
//! projects/          guest /workspace: the default project directory
//! server.log         proot + opencode output
//! state              {base,bin} fingerprints of what was extracted
//! ```
//!
//! The assets come from `scripts/android-runtime.py`; `scripts/android-build.sh` puts them in the
//! APK as `assets/opencode/*`, so a fresh install boots with no network access at all.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Local port for the bundled server. 127.0.0.1 only: nothing on the LAN can reach it.
pub const PORT: u16 = 18888;
pub const BASE_URL: &str = "http://127.0.0.1:18888";
/// The guest path the project directory is bound to; the server runs inside the container, so
/// sessions are created against this path, not the host one.
pub const WORKSPACE: &str = "/workspace";

const APK_BASE: &str = "assets/opencode/base.tar";
const APK_BIN: &str = "assets/opencode/opencode-bin";
const APK_VERSION: &str = "assets/opencode/version.txt";
const APK_PROOT_LIBS: [&str; 2] = [
    "assets/opencode/proot/libtalloc.so.2",
    "assets/opencode/proot/libandroid-shmem.so",
];

struct Paths {
    root: PathBuf,
    rootfs: PathBuf,
    proot_dir: PathBuf,
    home: PathBuf,
    projects: PathBuf,
    apk: PathBuf,
    lib_dir: PathBuf,
}

fn read_first_line(path: &Path) -> Option<String> {
    let mut s = String::new();
    File::open(path).ok()?.read_to_string(&mut s).ok()?;
    Some(s.lines().next().unwrap_or("").trim().to_owned())
}

/// The package's private data dir. The process name is the package name on Android.
fn data_dir() -> Option<PathBuf> {
    let name = read_first_line(Path::new("/proc/self/cmdline"))?;
    let name = name.split('\0').next().unwrap_or("").to_owned();
    if name.is_empty() || name.contains('/') {
        return None;
    }
    for base in ["/data/user/0", "/data/data"] {
        let dir = Path::new(base).join(&name);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

/// Where the loader put our `.so`, and the APK it came from.
fn lib_dir_and_apk() -> Option<(PathBuf, PathBuf)> {
    let maps = fs::read_to_string("/proc/self/maps").ok()?;
    let mut so = None;
    let mut apk = None;
    for line in maps.lines() {
        let Some(path) = line.split_whitespace().last() else { continue };
        if !path.starts_with('/') {
            continue;
        }
        if path.contains("libopencode_android.so") {
            so = Some(PathBuf::from(path));
        } else if path.ends_with("base.apk") {
            apk = Some(PathBuf::from(path));
        }
    }
    let so = so?;
    let lib_dir = so.parent()?.to_path_buf();
    let apk = apk.or_else(|| {
        // /data/app/~~hash/pkg-hash/lib/arm64/libopencode_android.so -> ../../base.apk
        let dir = lib_dir.parent()?.parent()?.join("base.apk");
        dir.is_file().then_some(dir)
    })?;
    Some((lib_dir, apk))
}

fn paths() -> Result<Paths, String> {
    let data = data_dir().ok_or("could not find the app's data directory")?;
    let (lib_dir, apk) = lib_dir_and_apk().ok_or("could not find the installed APK")?;
    let files = data.join("files");
    let root = files.join("opencode");
    Ok(Paths {
        rootfs: root.join("rootfs"),
        proot_dir: root.join("proot"),
        home: files.join("home"),
        projects: root.join("projects"),
        root,
        apk,
        lib_dir,
    })
}

fn entry_string(zip: &mut zip::ZipArchive<File>, name: &str) -> Result<String, String> {
    let mut entry = zip.by_name(name).map_err(|e| format!("{name}: {e}"))?;
    let mut s = String::new();
    entry.read_to_string(&mut s).map_err(|e| format!("{name}: {e}"))?;
    Ok(s)
}

fn marker<'a>(version: &'a str, key: &str) -> &'a str {
    version
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .map(str::trim)
        .unwrap_or("")
}

fn read_state(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// Copy one APK asset to `dest`, reporting roughly every 8 MiB.
fn copy_asset(
    zip: &mut zip::ZipArchive<File>,
    name: &str,
    dest: &Path,
    report: &mut dyn FnMut(&str),
    label: &str,
) -> Result<(), String> {
    let mut entry = zip.by_name(name).map_err(|e| format!("{name}: {e}"))?;
    let total = entry.size();
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("part");
    let mut out = File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut done: u64 = 0;
    let mut next_mark: u64 = 0;
    loop {
        let n = entry.read(&mut buf).map_err(|e| format!("{name}: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", tmp.display()))?;
        done += n as u64;
        if done >= next_mark {
            next_mark = done + (8 << 20);
            let pct = if total > 0 { done * 100 / total } else { 0 };
            report(&format!("{label} {pct}%"));
        }
    }
    drop(out);
    fs::rename(&tmp, dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(())
}

fn extract_base(
    zip: &mut zip::ZipArchive<File>,
    dest: &Path,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let entry = zip.by_name(APK_BASE).map_err(|e| format!("{APK_BASE}: {e}"))?;
    report("Unpacking the Linux system (first run only)…");
    let mut archive = tar::Archive::new(entry);
    let entries = archive.entries().map_err(|e| format!("{APK_BASE}: {e}"))?;
    let mut count = 0u32;
    for entry in entries {
        let mut entry = entry.map_err(|e| e.to_string())?;
        entry.unpack_in(dest).map_err(|e| format!("{APK_BASE}: {e}"))?;
        count += 1;
        if count % 128 == 0 {
            report(&format!("Unpacking the Linux system… {count} files"));
        }
    }
    Ok(())
}

fn write_resolv_conf(path: &Path) -> Result<(), String> {
    // The container's musl resolver reads this. Android has no /etc/resolv.conf of its own, so
    // prefer the first net.dnsN the platform exposes and fall back to public resolvers.
    let mut servers: Vec<String> = Vec::new();
    for prop in ["net.dns1", "net.dns2", "net.dns3"] {
        if let Ok(out) = Command::new("/system/bin/getprop").arg(prop).output() {
            let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || c == '.') {
                servers.push(value);
            }
        }
    }
    for fallback in ["8.8.8.8", "1.1.1.1"] {
        if !servers.iter().any(|s| s == fallback) {
            servers.push(fallback.to_owned());
        }
    }
    let mut body = String::new();
    for server in &servers {
        body.push_str("nameserver ");
        body.push_str(server);
        body.push('\n');
    }
    fs::write(path, body).map_err(|e| format!("{}: {e}", path.display()))
}

fn tail(path: &Path, limit: usize) -> String {
    let Ok(bytes) = fs::read(path) else { return String::new() };
    let start = bytes.len().saturating_sub(limit);
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}

/// The bundled server, with the password it was started with.
pub fn server() -> Option<opencode_kit::client::Server> {
    let password = password()?;
    Some(opencode_kit::client::Server::new(BASE_URL).with_password(&password))
}

/// The password stored for the bundled server, if it has been booted already.
pub fn password() -> Option<String> {
    let data = data_dir()?;
    let text = fs::read_to_string(data.join("files/opencode/server.pass")).ok()?;
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn ensure_password(p: &Paths) -> Result<String, String> {
    let path = p.root.join("server.pass");
    if let Ok(text) = fs::read_to_string(&path) {
        let text = text.trim().to_owned();
        if !text.is_empty() {
            return Ok(text);
        }
    }
    let mut bytes = [0u8; 24];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("reading /dev/urandom: {e}"))?;
    let password: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(&path, &password).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(password)
}

fn port_open() -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], PORT).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn http_ready(password: &str) -> bool {
    opencode_kit::client::Server::new(BASE_URL)
        .with_password(password)
        .get("/api/session?limit=1")
        .is_ok()
}

/// Kill a proot left behind by a previous app process (killed from adb, crashed, …). Its pid is
/// in `server.pid`; the command line check avoids signalling a recycled pid.
fn kill_stale(root: &Path) {
    let pid_file = root.join("server.pid");
    let Some(pid) = read_first_line(&pid_file) else { return };
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        let _ = fs::remove_file(&pid_file);
        return;
    }
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    if cmdline.windows(11).any(|w| w == b"libproot.so") {
        let _ = Command::new("/system/bin/kill").args(["-9", &pid]).status();
    }
    let _ = fs::remove_file(&pid_file);
}

fn proot_state() -> &'static Mutex<Option<Child>> {
    static CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    CHILD.get_or_init(|| Mutex::new(None))
}

fn spawn_server(p: &Paths, password: &str) -> Result<Child, String> {
    let proot = p.lib_dir.join("libproot.so");
    let loader = p.lib_dir.join("libproot-loader.so");
    let loader32 = p.lib_dir.join("libproot-loader32.so");
    let log_path = p.root.join("server.log");
    let log = File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let err = log.try_clone().map_err(|e| e.to_string())?;

    let inner = format!(
        "LD_PRELOAD=/lib/libc.so.6:/lib/libpthread.so.0:/lib/libutil.so.1:/lib/libdl.so.2 \
         opencode serve --port {PORT} --hostname 127.0.0.1"
    );

    let mut cmd = Command::new(&proot);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", "/root")
        .env("XDG_CONFIG_HOME", "/root/.config")
        .env("XDG_DATA_HOME", "/root/.local/share")
        .env("XDG_CACHE_HOME", "/root/.cache")
        .env("TMPDIR", "/tmp")
        .env("TERM", "xterm-256color")
        .env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt")
        .env("PROOT_TMP_DIR", p.proot_dir.join("tmp"))
        .env("LD_LIBRARY_PATH", &p.proot_dir)
        .env("PROOT_LOADER", &loader)
        .env("PROOT_LOADER_32", &loader32)
        .env("OPENCODE_SERVER_PASSWORD", password)
        .current_dir(&p.projects)
        .arg("-0")
        .arg("-r")
        .arg(&p.rootfs)
        .arg("-b")
        .arg(format!("{}:/workspace", p.projects.display()))
        .arg("-b")
        .arg(format!("{}:/root", p.home.display()))
        .arg("-b")
        .arg(format!("{}:/etc/resolv.conf", p.root.join("resolv.conf").display()))
        .arg("-b")
        .arg("/dev")
        .arg("-b")
        .arg("/proc")
        .arg("-b")
        .arg("/sys")
        .arg("-w")
        .arg("/workspace")
        .arg("--kill-on-exit")
        .arg("/bin/sh")
        .arg("-c")
        .arg(inner)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err));

    cmd.spawn().map_err(|e| format!("could not start proot: {e}"))
}

/// Restarts the bundled server after it stopped answering (memory pressure killed proot, or the
/// port was taken). One caller at a time; a server that already answers is a no-op.
pub fn ensure_running() -> Result<(), String> {
    static BOOT: Mutex<()> = Mutex::new(());
    let _guard = BOOT.lock().unwrap_or_else(|e| e.into_inner());
    boot(|_| {})
}

/// Make sure the runtime is extracted, start the server, and wait for it to answer.
///
/// Reuses a server that is already running, so an app restart is instant.
pub fn boot(mut report: impl FnMut(&str)) -> Result<(), String> {
    let p = paths()?;
    let password = ensure_password(&p)?;
    if http_ready(&password) {
        report("Server already running");
        return Ok(());
    }

    fs::create_dir_all(&p.root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&p.home).map_err(|e| e.to_string())?;
    fs::create_dir_all(&p.projects).map_err(|e| e.to_string())?;
    fs::create_dir_all(p.proot_dir.join("tmp")).map_err(|e| e.to_string())?;

    let apk = File::open(&p.apk).map_err(|e| format!("{}: {e}", p.apk.display()))?;
    let mut zip = zip::ZipArchive::new(apk).map_err(|e| format!("bad APK: {e}"))?;
    let version = entry_string(&mut zip, APK_VERSION)?;
    let base_fingerprint = marker(&version, "base");
    let bin_fingerprint = marker(&version, "bin");

    let state_path = p.root.join("state");
    let state = read_state(&state_path);
    let bin_path = p.rootfs.join("usr/local/bin/opencode");
    let base_ok = marker(&state, "base") == base_fingerprint && p.rootfs.join("bin/sh").exists();
    let bin_ok = marker(&state, "bin") == bin_fingerprint && bin_path.is_file();

    if !base_ok {
        report("Preparing the Linux system…");
        extract_base(&mut zip, &p.rootfs, &mut report)?;
    }

    if !bin_ok {
        report("Installing OpenCode…");
        copy_asset(&mut zip, APK_BIN, &bin_path, &mut report, "Installing OpenCode")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755));
        }
    }

    for asset in APK_PROOT_LIBS {
        let name = asset.rsplit('/').next().unwrap_or(asset);
        let dest = p.proot_dir.join(name);
        copy_asset(&mut zip, asset, &dest, &mut report, "Preparing proot")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
    }

    let new_state = format!("base={base_fingerprint}\nbin={bin_fingerprint}\n");
    if state != new_state {
        fs::write(&state_path, &new_state).map_err(|e| e.to_string())?;
    }

    write_resolv_conf(&p.root.join("resolv.conf"))?;
    kill_stale(&p.root);
    if port_open() {
        // Port busy but /session did not answer: an older server is still exiting.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && port_open() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    report("Starting OpenCode…");
    let child = spawn_server(&p, &password)?;
    let pid = child.id();
    let _ = fs::write(p.root.join("server.pid"), pid.to_string());
    *proot_state().lock().unwrap() = Some(child);

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut last_report = Instant::now();
    while Instant::now() < deadline {
        {
            let mut slot = proot_state().lock().unwrap();
            if let Some(child) = slot.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    *slot = None;
                    let log = tail(&p.root.join("server.log"), 1200);
                    return Err(format!("proot exited ({status}).\n{log}"));
                }
            }
        }
        if port_open() && http_ready(&password) {
            // Give the server one more moment so the first session fetch is not a 503.
            std::thread::sleep(Duration::from_millis(300));
            return Ok(());
        }
        if last_report.elapsed() > Duration::from_secs(5) {
            last_report = Instant::now();
            let log = tail(&p.root.join("server.log"), 160);
            let last = log.lines().last().unwrap_or("").to_owned();
            if last.is_empty() {
                report("Starting OpenCode…");
            } else {
                report(&format!("Starting OpenCode… {last}"));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "OpenCode did not answer on port {PORT} in time.\n{}",
        tail(&p.root.join("server.log"), 1200)
    ))
}

/// Stop the bundled server (used by "Restart").
pub fn stop() {
    {
        let mut slot = proot_state().lock().unwrap();
        if let Some(mut child) = slot.take() {
            let pid = child.id().to_string();
            let _ = Command::new("/system/bin/kill").args(["-9", pid.as_str()]).status();
            let _ = child.wait();
        }
    }
    // A server adopted from an earlier app process has no handle here: use its pid file.
    if let Ok(p) = paths() {
        kill_stale(&p.root);
    }
}
