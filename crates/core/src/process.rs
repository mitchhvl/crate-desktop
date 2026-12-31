//! Running yt-dlp and ffmpeg: no shell, a clean environment, output line by line, and
//! a guarantee that cancelling takes the whole process family down.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

/// A single line longer than this means the output is not what we think it is.
/// (yt-dlp prints a whole playlist as one line of JSON, so it has to be generous.)
const MAX_LINE: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    Out,
    Err,
}

#[derive(Debug, Clone)]
pub struct Cmd {
    program: PathBuf,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    path_dirs: Vec<PathBuf>,
}

impl Cmd {
    pub fn new(program: &Path) -> Self {
        Self { program: program.to_owned(), args: Vec::new(), cwd: None, path_dirs: Vec::new() }
    }
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }
    pub fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args.extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }
    pub fn cwd(mut self, dir: &Path) -> Self {
        self.cwd = Some(dir.to_owned());
        self
    }
    /// Extra folders to put on the child's `PATH`.
    pub fn path_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.path_dirs = dirs;
        self
    }

    fn name(&self) -> String {
        self.program.file_stem().unwrap_or(self.program.as_os_str()).to_string_lossy().into_owned()
    }

    fn build(&self) -> CommandWrap {
        let mut wrap = CommandWrap::with_new(&self.program, |cmd| {
            cmd.args(&self.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            // Never the folder Crate happens to have been started from: what lies there
            // must not be able to influence anything.
            if let Some(dir) = self.cwd.as_deref().or(self.program.parent()) {
                cmd.current_dir(dir);
            }
            cmd.env_clear().envs(clean_env(&self.path_dirs));
        });
        #[cfg(unix)]
        wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            wrap.wrap(process_wrap::tokio::CreationFlags(CREATE_NO_WINDOW));
            wrap.wrap(process_wrap::tokio::JobObject);
        }
        wrap.wrap(process_wrap::tokio::KillOnDrop);
        wrap
    }
}

/// Pass on only what a downloader needs. Things like `PYTHONPATH`, `DYLD_*` or
/// `LD_PRELOAD` would let the surroundings change what our tools do.
fn clean_env(extra_path: &[PathBuf]) -> Vec<(OsString, OsString)> {
    const KEEP: [&str; 26] = [
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
        "WINDIR",
        "SYSTEMDRIVE",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "COMSPEC",
        "PATHEXT",
        "PROGRAMDATA",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "XDG_RUNTIME_DIR",
        "NUMBER_OF_PROCESSORS",
    ];
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(key, _)| key.to_str().is_some_and(|k| KEEP.contains(&k.to_ascii_uppercase().as_str())))
        .collect();
    let system = if cfg!(windows) {
        std::env::var_os("PATH").unwrap_or_default()
    } else {
        OsString::from("/usr/bin:/bin:/usr/sbin:/sbin")
    };
    let dirs = extra_path.iter().cloned().chain(std::env::split_paths(&system));
    if let Ok(path) = std::env::join_paths(dirs) {
        env.push(("PATH".into(), path));
    }
    env.push(("PYTHONUTF8".into(), "1".into()));
    env.push(("PYTHONUNBUFFERED".into(), "1".into()));
    env
}

static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// After everything has been cancelled: wait until the last process is gone, but not
/// forever. Blocks, so not for use inside the async runtime.
pub fn wait_for_all(patience: Duration) {
    let deadline = std::time::Instant::now() + patience;
    while RUNNING.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Kills the process group if the surrounding future is dropped before the child exits.
struct Guard {
    child: Box<dyn ChildWrapper>,
    done: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.child.start_kill();
        }
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Guard {
    async fn kill(&mut self) {
        let _ = self.child.start_kill();
        // A process stuck on a dead network drive may not go away at once; do not let
        // that hold up the queue.
        let _ = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
        self.done = true;
    }
}

fn spawn(cmd: &Cmd) -> Result<Guard> {
    let child = cmd.build().spawn().map_err(Error::io(format!("could not start {}", cmd.name())))?;
    RUNNING.fetch_add(1, Ordering::SeqCst);
    Ok(Guard { child, done: false })
}

/// Run a command and hand every line of output to `on_line` as it arrives.
///
/// Returning `false` from `on_line` stops the process; that counts as success and
/// yields `None`. `idle` is how long it may stay completely silent before it is
/// considered stuck.
pub async fn run_lines(
    cmd: &Cmd,
    cancel: &CancellationToken,
    idle: Duration,
    mut on_line: impl FnMut(Pipe, &str) -> bool,
) -> Result<Option<ExitStatus>> {
    let mut guard = spawn(cmd)?;
    let broken = || Error::invalid("the process has no output pipes");
    let mut out = BufReader::with_capacity(64 << 10, guard.child.stdout().take().ok_or_else(broken)?);
    let mut err = BufReader::with_capacity(16 << 10, guard.child.stderr().take().ok_or_else(broken)?);
    // Line buffers live outside the loop: `select!` may drop a half-finished read, and
    // whatever was already consumed must not be lost with it.
    let (mut out_line, mut err_line) = (Partial::default(), Partial::default());
    let (mut out_open, mut err_open) = (true, true);
    let deadline = tokio::time::sleep(idle);
    tokio::pin!(deadline);

    while out_open || err_open {
        let (pipe, read) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                guard.kill().await;
                return Err(Error::Cancelled);
            }
            read = out_line.next(&mut out), if out_open => (Pipe::Out, read),
            read = err_line.next(&mut err), if err_open => (Pipe::Err, read),
            () = &mut deadline => {
                guard.kill().await;
                return Err(Error::Tool {
                    message: format!("{} stalled: no activity for {} seconds", cmd.name(), idle.as_secs()),
                    log: String::new(),
                });
            }
        };
        deadline.as_mut().reset(Instant::now() + idle);
        let slot = if pipe == Pipe::Out { &mut out_line } else { &mut err_line };
        match read {
            Ok(true) => {
                let keep_going = on_line(pipe, &String::from_utf8_lossy(&slot.line));
                slot.line.clear();
                if !keep_going {
                    guard.kill().await;
                    return Ok(None);
                }
            }
            Ok(false) if pipe == Pipe::Out => out_open = false,
            Ok(false) => err_open = false,
            Err(source) => {
                guard.kill().await;
                return Err(Error::Io { context: format!("could not read the output of {}", cmd.name()), source });
            }
        }
    }
    let status = tokio::select! {
        () = cancel.cancelled() => {
            guard.kill().await;
            return Err(Error::Cancelled);
        }
        status = guard.child.wait() => status.map_err(Error::io(format!("{} ended unexpectedly", cmd.name())))?,
    };
    guard.done = true;
    Ok(Some(status))
}

/// A line reader that survives being cancelled half-way.
#[derive(Default)]
struct Partial {
    line: Vec<u8>,
}

impl Partial {
    async fn next(&mut self, reader: &mut (impl AsyncBufRead + Unpin)) -> std::io::Result<bool> {
        loop {
            // `fill_buf` is cancel safe, and there is no await between it and `consume`.
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                return Ok(!self.line.is_empty());
            }
            let end = chunk.iter().position(|b| matches!(b, b'\n' | b'\r'));
            let take = end.unwrap_or(chunk.len());
            if self.line.len() + take > MAX_LINE {
                return Err(std::io::Error::other("a line of output is unreasonably long"));
            }
            self.line.extend_from_slice(&chunk[..take]);
            reader.consume(end.map_or(take, |e| e + 1));
            if end.is_some() && !self.line.is_empty() {
                return Ok(true);
            }
        }
    }
}

pub struct Captured {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Run a command to completion and collect its output, up to `max` bytes.
pub async fn capture(cmd: &Cmd, cancel: &CancellationToken, limit: Duration, max: usize) -> Result<Captured> {
    let mut guard = spawn(cmd)?;
    let broken = || Error::invalid("the process has no output pipes");
    let out = guard.child.stdout().take().ok_or_else(broken)?;
    let err = guard.child.stderr().take().ok_or_else(broken)?;
    let work = async {
        let (stdout, stderr) = tokio::try_join!(read_capped(out, max), read_tail(err))?;
        Ok::<_, std::io::Error>((stdout, stderr, guard.child.wait().await?))
    };
    let result = tokio::select! {
        () = cancel.cancelled() => Err(Error::Cancelled),
        done = tokio::time::timeout(limit, work) => match done {
            Err(_) => Err(Error::Tool {
                message: format!("{} timed out after {} seconds", cmd.name(), limit.as_secs()),
                log: String::new(),
            }),
            Ok(Err(source)) => Err(Error::Io { context: format!("could not run {}", cmd.name()), source }),
            Ok(Ok(done)) => Ok(done),
        },
    };
    match result {
        Ok((stdout, stderr, status)) => {
            guard.done = true;
            Ok(Captured { status, stdout, stderr: String::from_utf8_lossy(&stderr).into_owned() })
        }
        Err(err) => {
            guard.kill().await;
            Err(err)
        }
    }
}

async fn read_capped(reader: impl AsyncRead + Unpin, max: usize) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(max as u64 + 1).read_to_end(&mut data).await?;
    if data.len() > max { Err(std::io::Error::other("more output than expected")) } else { Ok(data) }
}

/// Drain a pipe completely but remember only the last part of it.
async fn read_tail(mut reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    const KEEP: usize = 64 << 10;
    let mut data = Vec::new();
    let mut chunk = [0u8; 8 << 10];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&chunk[..n]);
        if data.len() > 2 * KEEP {
            data.drain(..data.len() - KEEP);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Cmd {
        Cmd::new(Path::new("/bin/sh")).arg("-c").arg(script)
    }
    const IDLE: Duration = Duration::from_secs(10);

    fn alive(pid: &str) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    async fn gone(pid: &str) -> bool {
        for _ in 0..50 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn lines_from_both_pipes_arrive() {
        let mut seen = Vec::new();
        let script = "echo one; echo two >&2; printf 'a\\rb\\r\\n'; printf 'no newline'";
        let status = run_lines(&sh(script), &CancellationToken::new(), IDLE, |p, l| {
            seen.push((p, l.to_owned()));
            true
        })
        .await
        .unwrap()
        .unwrap();
        assert!(status.success());
        let out: Vec<_> = seen.iter().filter(|(p, _)| *p == Pipe::Out).map(|(_, l)| l.as_str()).collect();
        assert_eq!(out, ["one", "a", "b", "no newline"]);
        assert!(seen.contains(&(Pipe::Err, "two".into())));
    }

    #[tokio::test]
    async fn cancelling_kills_grandchildren_too() {
        let cancel = CancellationToken::new();
        let mut pid = String::new();
        let started = Instant::now();
        let result = run_lines(&sh("sleep 60 & echo $!; wait"), &cancel, IDLE, |_, l| {
            pid = l.to_owned();
            cancel.cancel();
            true
        })
        .await;
        assert!(matches!(result, Err(Error::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(gone(&pid).await, "the grandchild must be gone");
    }

    #[tokio::test]
    async fn dropping_the_future_kills_the_family() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            run_lines(&sh("sleep 60 & echo $!; wait"), &CancellationToken::new(), IDLE, |_, l| {
                tx.send(l.to_owned()).is_ok()
            })
            .await
        });
        let pid = rx.recv().await.unwrap();
        task.abort();
        assert!(gone(&pid).await);
    }

    #[tokio::test]
    async fn silence_is_detected() {
        let err = run_lines(&sh("sleep 30"), &CancellationToken::new(), Duration::from_millis(200), |_, _| true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("stalled") && err.is_transient());
    }

    #[tokio::test]
    async fn stopping_early_is_not_an_error() {
        let done = run_lines(&sh("echo a; sleep 30"), &CancellationToken::new(), IDLE, |_, _| false).await.unwrap();
        assert!(done.is_none());
    }

    #[tokio::test]
    async fn the_environment_is_clean() {
        let out = capture(&sh("env"), &CancellationToken::new(), IDLE, 1 << 20).await.unwrap();
        let env = String::from_utf8(out.stdout).unwrap();
        assert!(env.contains("PATH=/usr/bin:/bin"));
        // Cargo sets plenty of variables for tests; none of them may leak through.
        assert!(!env.contains("CARGO"), "{env}");
        let out = capture(&sh("pwd"), &CancellationToken::new(), IDLE, 1 << 10).await.unwrap();
        // On many Linux systems, /bin is a link to /usr/bin.
        let folder = Path::new("/bin").canonicalize().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim_end(), folder.to_str().unwrap());
    }

    #[tokio::test]
    async fn output_and_time_are_limited() {
        let token = CancellationToken::new();
        assert!(capture(&sh("yes"), &token, IDLE, 1000).await.is_err());
        let err = capture(&sh("sleep 30"), &token, Duration::from_millis(200), 1000).await.err().unwrap();
        assert!(err.to_string().contains("timed out"));
        assert!(capture(&Cmd::new(Path::new("/no/such/tool")), &token, IDLE, 1).await.is_err());
    }
}
