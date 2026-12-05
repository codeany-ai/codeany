//! This device's shells, for the terminal panel of another device whose
//! window shows a workspace here.
//!
//! A local WebSocket server, reached like the agl daemon and the thread
//! service: through a paired device's encrypted link or the relay, and only
//! while this device shares its agents. One connection is one shell:
//!
//! ```text
//!   → {"open":{"cwd":"/path","cols":80,"rows":24}}     (text, first)
//!   ← {"ok":true} | {"error":"…"}
//!   → keys (binary) · {"resize":{"cols":…,"rows":…}}  (text)
//!   ← output (binary) · {"exit":true} when the shell ends
//! ```
//!
//! Closing the connection ends the shell.

use anyhow::{Context as _, Result};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// The service another device asks for.
pub const SERVICE: &str = "codeany.pty";

static URL: tokio::sync::Mutex<Option<String>> = tokio::sync::Mutex::const_new(None);

/// The local URL of the shell service, started on first use.
pub async fn server_url() -> Result<String> {
    let mut started = URL.lock().await;
    if let Some(url) = started.clone() {
        return Ok(url);
    }
    // The cached listener must outlive whichever caller first opens it.
    let runtime = crate::agl_bridge::runtime();
    let listener = runtime.spawn(TcpListener::bind(("127.0.0.1", 0))).await??;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let url = format!("ws://127.0.0.1:{port}/pty?token={token}");
    runtime.spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    eprintln!("codeany: pty listener accept error: {err}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let token = token.clone();
            tokio::spawn(async move {
                use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
                let check = |req: &Request, resp: Response| {
                    let ok = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == format!("token={token}")));
                    if ok {
                        Ok(resp)
                    } else {
                        let mut refused = ErrorResponse::new(None);
                        *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refused)
                    }
                };
                if let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await {
                    serve(ws).await;
                }
            });
        }
    });
    *started = Some(url.clone());
    Ok(url)
}

async fn serve(mut ws: WebSocketStream<TcpStream>) {
    // The first message says where the shell opens and how big it is.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else { return };
    let request: Value = serde_json::from_str(&text).unwrap_or_default();
    let open = &request["open"];
    if !open.is_object() {
        let _ = ws.send(Message::Text(json!({ "error": "unknown request" }).to_string().into())).await;
        return;
    }
    let cwd = match resolve_cwd(open) {
        Ok(cwd) => cwd,
        Err(error) => {
            let _ = ws.send(Message::Text(json!({ "error": format!("{error:#}") }).to_string().into())).await;
            return;
        }
    };
    let size = (cells(&open["cols"], 80), cells(&open["rows"], 24));
    shell::run(ws, cwd, size).await;
}

/// Expand leading `~` or `~/` against this device's user home directory.
fn expand_cwd(raw: &str) -> std::path::PathBuf {
    if raw == "~" {
        return crate::paths::user_home();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return crate::paths::user_home().join(rest.trim_start_matches('/'));
    }
    std::path::PathBuf::from(raw)
}

/// Resolve the requested directory, or let the shell start in the user's home.
fn resolve_cwd(open: &Value) -> Result<Option<std::path::PathBuf>> {
    if let Some(raw) = open["cwd"].as_str().filter(|s| !s.is_empty()) {
        let dir = expand_cwd(raw);
        anyhow::ensure!(dir.is_dir(), "Terminal directory is unavailable: {}", dir.display());
        return Ok(Some(dir));
    }
    if let Some(bot) = open["bot"].as_str() {
        crate::desktop_core::check_profile_id(bot)?;
        let dir = crate::paths::bot_dir(bot).join("workspace");
        std::fs::create_dir_all(&dir).with_context(|| format!("Cannot open terminal directory: {}", dir.display()))?;
        return Ok(Some(dir));
    }
    Ok(None)
}

/// A terminal dimension from the wire, within what a PTY takes.
fn cells(value: &Value, default: u16) -> u16 {
    value.as_u64().map(|n| n.clamp(2, 1000) as u16).unwrap_or(default)
}

#[cfg(not(unix))]
mod shell {
    use super::*;

    pub async fn run(mut ws: WebSocketStream<TcpStream>, _cwd: Option<std::path::PathBuf>, _size: (u16, u16)) {
        let error = "that device cannot share its terminal yet (Windows)";
        let _ = ws.send(Message::Text(json!({ "error": error }).to_string().into())).await;
    }
}

#[cfg(unix)]
mod shell {
    use std::{
        ffi::{CStr, CString},
        fs::File,
        io::{Read as _, Write as _},
        mem::MaybeUninit,
        os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        os::unix::{ffi::OsStrExt as _, process::CommandExt as _},
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        sync::Mutex,
    };

    use super::*;

    /// Serializes calls to `ptsname(3)`, which returns a static buffer on macOS.
    static PTSNAME_LOCK: Mutex<()> = Mutex::new(());

    fn winsize((cols, rows): (u16, u16)) -> libc::winsize {
        libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols.saturating_mul(8),
            ws_ypixel: rows.saturating_mul(16),
        }
    }

    fn set_cloexec(fd: libc::c_int) -> std::io::Result<()> {
        // SAFETY: plain fcntl calls on an owned descriptor.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Open a POSIX PTY controller/user pair directly without registering any
    /// `signal-hook` `SIGCHLD` self-pipe (which deadlocks macOS after 8192
    /// `SIGCHLD`s when the read end is not polled).
    fn open_pty(size: (u16, u16)) -> Result<(OwnedFd, OwnedFd)> {
        // SAFETY: POSIX PTY allocation sequence; every fd is wrapped in OwnedFd immediately.
        let master = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("posix_openpt");
            }
            OwnedFd::from_raw_fd(fd)
        };
        set_cloexec(master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
        // SAFETY: `master` is a valid open PTY controller fd.
        unsafe {
            if libc::grantpt(master.as_raw_fd()) != 0 {
                return Err(std::io::Error::last_os_error()).context("grantpt");
            }
            if libc::unlockpt(master.as_raw_fd()) != 0 {
                return Err(std::io::Error::last_os_error()).context("unlockpt");
            }
        }
        let slave_path = {
            let _guard = PTSNAME_LOCK.lock().unwrap();
            // SAFETY: serialized by `PTSNAME_LOCK` and copied immediately into a CString.
            unsafe {
                let ptr = libc::ptsname(master.as_raw_fd());
                if ptr.is_null() {
                    return Err(std::io::Error::last_os_error()).context("ptsname");
                }
                CStr::from_ptr(ptr).to_owned()
            }
        };
        // SAFETY: `slave_path` is a NUL-terminated path returned by `ptsname`.
        let slave = unsafe {
            let fd = libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("open PTY slave");
            }
            OwnedFd::from_raw_fd(fd)
        };
        set_cloexec(slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;

        let ws = winsize(size);
        // SAFETY: `master` is a valid PTY fd and `ws` is a valid `winsize`.
        unsafe {
            let _ = libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        // SAFETY: `master` is a valid PTY fd; configure UTF-8 input mode.
        unsafe {
            let mut termios = MaybeUninit::<libc::termios>::uninit();
            if libc::tcgetattr(master.as_raw_fd(), termios.as_mut_ptr()) == 0 {
                let mut termios = termios.assume_init();
                termios.c_iflag |= libc::IUTF8;
                let _ = libc::tcsetattr(master.as_raw_fd(), libc::TCSANOW, &termios);
            }
        }

        Ok((master, slave))
    }

    struct ShellUser {
        user: String,
        home: String,
        shell: String,
    }

    impl ShellUser {
        fn from_env() -> Result<Self> {
            let mut buf = [0u8; 4096];
            let mut entry = MaybeUninit::<libc::passwd>::uninit();
            let mut res: *mut libc::passwd = std::ptr::null_mut();
            // SAFETY: `getpwuid_r` writes into our stack buffers and sets `res`.
            let pw = unsafe {
                let uid = libc::getuid();
                let status = libc::getpwuid_r(
                    uid,
                    entry.as_mut_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    &mut res,
                );
                if status == 0 && !res.is_null() {
                    let entry = entry.assume_init();
                    Some((
                        CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned(),
                        CStr::from_ptr(entry.pw_dir).to_string_lossy().into_owned(),
                        CStr::from_ptr(entry.pw_shell).to_string_lossy().into_owned(),
                    ))
                } else {
                    None
                }
            };

            let user = std::env::var("USER")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| pw.as_ref().map(|(u, _, _)| u.clone()))
                .context("determine user name for shell")?;
            let home = std::env::var("HOME")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| pw.as_ref().map(|(_, h, _)| h.clone()))
                .context("determine home directory for shell")?;
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| pw.as_ref().map(|(_, _, s)| s.clone()))
                .unwrap_or_else(|| "/bin/sh".to_string());

            Ok(Self { user, home, shell })
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn default_shell_command(shell: &str, _user: &str, _home: &str) -> Command {
        Command::new(shell)
    }

    #[cfg(target_os = "macos")]
    fn default_shell_command(shell: &str, user: &str, home: &str) -> Command {
        let shell_name = shell.rsplit('/').next().unwrap_or(shell);
        let quoted_shell = shell.replace('\'', "'\\''");
        let quoted_name = shell_name.replace('\'', "'\\''");
        let exec = format!("exec -a '-{quoted_name}' '{quoted_shell}'");
        let has_home_hushlogin = Path::new(home).join(".hushlogin").exists();
        let flags = if has_home_hushlogin { "-qflp" } else { "-flp" };
        let mut login = Command::new("/usr/bin/login");
        login.args([flags, user, "/bin/zsh", "-fc", &exec]);
        login
    }

    struct UnixPty {
        child: Child,
        file: Option<File>,
    }

    impl UnixPty {
        fn resize(&self, size: (u16, u16)) {
            if let Some(file) = self.file.as_ref() {
                let ws = winsize(size);
                // SAFETY: `file` is an open PTY master fd and `ws` is a valid `winsize`.
                unsafe {
                    let _ = libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
                }
            }
        }
    }

    impl Drop for UnixPty {
        fn drop(&mut self) {
            self.file.take();
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                // SAFETY: send SIGHUP to the shell session we spawned.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGHUP);
                    let _ = libc::kill(pid, libc::SIGHUP);
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) | Err(_) => return,
                    Ok(None) if std::time::Instant::now() >= deadline => break,
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
            if pid > 0 {
                // SAFETY: escalate to SIGKILL if the shell ignored SIGHUP.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The login shell on a new PTY, and the PTY's end to read and write.
    fn spawn(cwd: Option<PathBuf>, size: (u16, u16)) -> Result<(UnixPty, File)> {
        let (master, slave) = open_pty(size)?;
        let user = ShellUser::from_env()?;
        let working_directory = cwd
            .or_else(|| Some(PathBuf::from(&user.home)))
            .and_then(|path| CString::new(path.as_os_str().as_bytes()).ok());

        let mut builder = default_shell_command(&user.shell, &user.user, &user.home);
        builder.stdin(Stdio::from(slave.try_clone()?));
        builder.stderr(Stdio::from(slave.try_clone()?));
        builder.stdout(Stdio::from(slave));
        builder.env("USER", &user.user);
        builder.env("HOME", &user.home);
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");
        builder.env("TERM_PROGRAM", "codeany");
        builder.env_remove("XDG_ACTIVATION_TOKEN");
        builder.env_remove("DESKTOP_STARTUP_ID");
        crate::agl_bridge::restore_agent_env(&mut builder);

        // SAFETY: only async-signal-safe syscalls are invoked in `pre_exec`.
        unsafe {
            builder.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(dir) = working_directory.as_ref() {
                    libc::chdir(dir.as_ptr());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGALRM, libc::SIG_DFL);
                Ok(())
            });
        }

        let child = builder.spawn().context("spawn shell")?;
        let master_file = File::from(master);
        let file = master_file.try_clone()?;
        Ok((UnixPty { child, file: Some(master_file) }, file))
    }

    pub async fn run(ws: WebSocketStream<TcpStream>, cwd: Option<PathBuf>, size: (u16, u16)) {
        let (mut sink, mut stream) = ws.split();
        let spawned = spawn(cwd, size).and_then(|(pty, file)| Ok((pty, file.try_clone()?, file)));
        let (pty, mut reader, mut writer) = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                let _ = sink.send(Message::Text(json!({ "error": format!("{err:#}") }).to_string().into())).await;
                return;
            }
        };
        if sink.send(Message::Text(json!({ "ok": true }).to_string().into())).await.is_err() {
            tokio::task::spawn_blocking(move || drop(pty));
            return;
        }

        // Output: a thread reads the PTY; a full channel holds it back when
        // the other device reads slower than the shell writes.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    // The shell and everything it started let go of the PTY.
                    Ok(0) => break,
                    Ok(n) => {
                        if out_tx.blocking_send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        // Input: a thread too, so a shell that is not reading cannot stall
        // the connection.
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = in_rx.recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
            }
        });

        loop {
            tokio::select! {
                chunk = out_rx.recv() => match chunk {
                    Some(bytes) => {
                        if sink.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let _ = sink.send(Message::Text(json!({ "exit": true }).to_string().into())).await;
                        let _ = sink.close().await;
                        break;
                    }
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        if in_tx.send(bytes.to_vec()).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let request: Value = serde_json::from_str(&text).unwrap_or_default();
                        let resize = &request["resize"];
                        if resize.is_object() {
                            pty.resize((cells(&resize["cols"], 80), cells(&resize["rows"], 24)));
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        // Hangs the shell up and waits for it: off the runtime's threads.
        tokio::task::spawn_blocking(move || drop(pty));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Read output until `needle` shows up in it.
    async fn read_until<S>(ws: &mut S, needle: &str) -> String
    where
        S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let mut seen = String::new();
        while !seen.contains(needle) {
            match ws.next().await {
                Some(Ok(Message::Binary(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                Some(Ok(Message::Text(text))) => seen.push_str(&text),
                other => panic!("the shell stopped before `{needle}`: {other:?}\n{seen}"),
            }
        }
        seen
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shell_opens_in_the_folder_runs_and_exits() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let url = server_url().await.unwrap();
        // Without the token there is no shell.
        assert!(tokio_tungstenite::connect_async(url.split('?').next().unwrap()).await.is_err());

        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let open = json!({ "open": { "cwd": dir, "cols": 100, "rows": 30 } });
        ws.send(Message::Text(open.to_string().into())).await.unwrap();
        let all = async {
            assert!(read_until(&mut ws, "ok").await.contains(r#""ok":true"#));
            // The arithmetic keeps the typed command's echo from matching.
            ws.send(Message::Binary(b"echo pty-$((40+2)); pwd; stty size\r".to_vec().into())).await.unwrap();
            let out = read_until(&mut ws, "30 100").await;
            assert!(out.contains("pty-42"), "{out}");
            assert!(out.contains(dir.to_str().unwrap()), "{out}");
            ws.send(Message::Text(json!({ "resize": { "cols": 90, "rows": 20 } }).to_string().into())).await.unwrap();
            ws.send(Message::Binary(b"stty size\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, "20 90").await;
            ws.send(Message::Binary(b"exit\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, r#""exit":true"#).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), all).await.expect("the shell answers in time");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_shell_does_not_deadlock_on_sigchld_flood() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let open = json!({ "open": { "cwd": dir, "cols": 80, "rows": 24 } });
        ws.send(Message::Text(open.to_string().into())).await.unwrap();
        let all = async {
            assert!(read_until(&mut ws, "ok").await.contains(r#""ok":true"#));
            // Previously, alacritty_terminal registered a signal-hook SIGCHLD
            // UnixStream pair whose 8192-byte buffer filled and deadlocked macOS.
            for _ in 0..9000 {
                // SAFETY: raising SIGCHLD in-process is harmless when ignored/non-blocking.
                unsafe {
                    libc::raise(libc::SIGCHLD);
                }
            }
            ws.send(Message::Binary(b"echo still-alive\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, "still-alive").await;
            ws.send(Message::Binary(b"exit\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, r#""exit":true"#).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), all).await.expect("shell survived SIGCHLD flood");
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    #[test]
    fn expands_tilde_and_reports_an_unavailable_directory() {
        let home = crate::paths::user_home();
        assert_eq!(expand_cwd("~"), home);
        assert_eq!(expand_cwd("~/code/app"), home.join("code/app"));
        assert_eq!(expand_cwd("/tmp/demo"), std::path::PathBuf::from("/tmp/demo"));

        assert_eq!(resolve_cwd(&json!({ "cwd": "~", "bot": "another-bot" })).unwrap(), Some(home));
        assert_eq!(resolve_cwd(&json!({ "cwd": "" })).unwrap(), None);
        let missing = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        assert!(resolve_cwd(&json!({ "cwd": missing })).unwrap_err().to_string().contains(missing.to_str().unwrap()));
        assert!(resolve_cwd(&json!({ "bot": "../escape" })).is_err());
    }
}
