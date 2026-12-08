//! The one place git is invoked. [`Git`] wraps `std::process::Command`,
//! always runs `git -C <repo>`, and always sets `GIT_TERMINAL_PROMPT=0` so a
//! GUI-launched git can never block waiting on a tty credential prompt.
//!
//! Error strings are user-facing sentences: [`failure_message`] prefers the
//! last non-empty stderr line (git's own words are usually the best UI copy),
//! stripped of `fatal:`/`error:` prefixes, capitalized and punctuated.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The captured result of a git invocation.
#[derive(Debug)]
pub struct GitOutput {
    /// Exit code, or -1 when the process was killed by a signal.
    pub status: i32,
    /// stdout, lossily decoded (git output is not always UTF-8).
    pub stdout: String,
    /// stderr — progress output lands here even on success.
    pub stderr: String,
}

/// The captured result of a git invocation that emits binary data
/// (`cat-file -p` on an image blob); stdout stays undecoded.
#[derive(Debug)]
pub struct GitBytes {
    /// Exit code, or -1 when the process was killed by a signal.
    pub status: i32,
    /// stdout, raw bytes.
    pub stdout: Vec<u8>,
}

impl GitBytes {
    /// Whether git exited with status 0.
    pub fn ok(&self) -> bool {
        self.status == 0
    }
}

impl GitOutput {
    /// Whether git exited with status 0.
    pub fn ok(&self) -> bool {
        self.status == 0
    }
}

/// Runs the system `git` inside one repository directory.
///
/// Cheap to clone — it only carries the repo path.
#[derive(Clone, Debug)]
pub struct Git {
    repo: PathBuf,
    config: Vec<(String, String)>,
}

impl Git {
    /// A runner anchored at `repo` — any path inside the working tree. Every
    /// command is invoked as `git -C <repo> <args>`.
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self {
            repo: repo.into(),
            config: Vec::new(),
        }
    }

    /// The directory commands run in.
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Command-scoped fallback: credentials are read by the helper, never
    /// placed in config, argv or the environment.
    pub fn with_github_credentials(mut self, executable: &Path) -> Self {
        let quoted = executable.to_string_lossy().replace('\'', "'\\''");
        self.config.push((
            "credential.https://github.com.helper".into(),
            format!("!'{quoted}' --github-credential"),
        ));
        self
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            // Read-only commands may otherwise take index.lock just to
            // refresh stat info — and race a stage/commit the user just
            // clicked. Writes take the locks they actually need regardless.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(&self.repo)
            .stdin(Stdio::null());
        for (key, value) in &self.config {
            cmd.arg("-c").arg(format!("{key}={value}"));
        }
        cmd
    }

    #[cfg(test)]
    pub(crate) fn command_for_test(&self) -> String {
        self.command()
            .get_args()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Run `git <args>`, capturing output. Never `Err`s on a non-zero exit —
    /// check [`GitOutput::ok`] — only when git can't be spawned. Use
    /// [`Git::run`] for operations that must succeed.
    pub fn try_run<I, S>(&self, args: I) -> Result<GitOutput, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = self.command();
        cmd.args(args);
        finish(cmd.output())
    }

    /// Like [`Git::try_run`] but pipes `input` into git's stdin —
    /// for `git apply -`, `git commit -F -`, etc.
    pub fn try_run_stdin<I, S>(&self, args: I, input: &str) -> Result<GitOutput, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = self.command();
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(spawn_err)?;
        if let Some(mut stdin) = child.stdin.take() {
            // git may exit before reading all of stdin (e.g. a patch it can't
            // apply); its real error then arrives via wait_with_output.
            let _ = stdin.write_all(input.as_bytes());
        }
        finish(child.wait_with_output())
    }

    /// Run `git <args>` like [`Git::try_run`], but keep stdout as raw bytes —
    /// for commands whose output isn't text (a `cat-file` on a binary blob).
    /// Non-zero exits are still reported through [`GitBytes::ok`].
    pub fn try_run_bytes<I, S>(&self, args: I) -> Result<GitBytes, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = self.command();
        cmd.args(args);
        let out = cmd.output().map_err(spawn_err)?;
        Ok(GitBytes {
            status: out.status.code().unwrap_or(-1),
            stdout: out.stdout,
        })
    }

    /// Run `git <args>`; `Err` when the exit code is non-zero. The message is
    /// [`failure_message`], or `git <args> exited with status N` when git
    /// printed nothing.
    pub fn run<I, S>(&self, args: I) -> Result<GitOutput, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<S> = args.into_iter().collect();
        let out = self.try_run(&args)?;
        if out.ok() {
            return Ok(out);
        }
        Err(run_failure(&out, &args))
    }

    /// Like [`Git::run`], but hands stderr to `on_line` as git writes it.
    /// Progress meters redraw with `\r`, so both `\r` and `\n` end a line.
    pub fn run_streaming<I, S>(
        &self,
        args: I,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<GitOutput, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<S> = args.into_iter().collect();
        let mut cmd = self.command();
        cmd.args(&args);
        let out = stream(cmd, on_line)?;
        if out.ok() {
            return Ok(out);
        }
        Err(run_failure(&out, &args))
    }

    /// Like [`Git::run`] but pipes `input` into git's stdin.
    pub fn run_stdin<I, S>(&self, args: I, input: &str) -> Result<GitOutput, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<S> = args.into_iter().collect();
        let out = self.try_run_stdin(&args, input)?;
        if out.ok() {
            return Ok(out);
        }
        Err(run_failure(&out, &args))
    }
}

/// Run `git <args>` outside any repository (e.g. `git --version`), still with
/// `GIT_TERMINAL_PROMPT=0`.
pub fn run_global<I, S>(args: I) -> Result<GitOutput, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(&args)
        .stdin(Stdio::null());
    let out = finish(cmd.output())?;
    if out.ok() {
        return Ok(out);
    }
    Err(run_failure(&out, &args))
}

/// The user-facing sentence for a failed git call: the last non-empty stderr
/// line (or stdout — git occasionally reports errors there, e.g. "nothing to
/// commit"), with `fatal:`/`error:` prefixes stripped, capitalized and
/// punctuated. Bare "Aborting" trailers are skipped — the line above them
/// carries the actual reason. Empty when git printed nothing at all.
pub fn failure_message(out: &GitOutput) -> String {
    // Prefer explicit error/fatal lines — advice (`hint:` …) trails the real
    // reason and reads badly as a toast. Fall back to the last meaningful line.
    let lines = || {
        out.stderr
            .lines()
            .chain(out.stdout.lines())
            .map(str::trim)
            .filter(|l| {
                !l.is_empty() && l.trim_end_matches('.') != "Aborting" && !l.starts_with("hint:")
            })
    };
    for line in lines().rev() {
        if line.starts_with("error:") || line.starts_with("fatal:") {
            return polish(line);
        }
    }
    lines().next_back().map(polish).unwrap_or_default()
}

fn run_failure<S: AsRef<OsStr>>(out: &GitOutput, args: &[S]) -> String {
    let msg = failure_message(out);
    if !msg.is_empty() {
        return msg;
    }
    let display = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    format!("git {display} exited with status {}.", out.status)
}

/// Turn a raw git stderr line into a sentence: drop the `fatal:`/`error:`
/// prefix, capitalize the first letter, ensure terminal punctuation.
fn polish(line: &str) -> String {
    let mut s = line.trim();
    for prefix in ["fatal:", "error:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
            break;
        }
    }
    let mut out = String::with_capacity(s.len() + 2);
    let mut chars = s.chars();
    if let Some(first) = chars.next() {
        out.extend(first.to_uppercase());
        out.push_str(chars.as_str());
    }
    if !out.is_empty() && !matches!(out.chars().last(), Some('.' | '!' | '?')) {
        out.push('.');
    }
    out
}

fn spawn_err(e: std::io::Error) -> String {
    format!("Couldn't launch git — {e}. Is it installed?")
}

/// A streaming command whose output stops for this long is killed — a
/// stuck network or an SSH prompt nobody can answer would otherwise wedge
/// the op lane forever. Generous because a big pack step can be quiet for
/// a while; this is a hang detector, not a deadline.
const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Run `cmd` with stdout collected on a helper thread and stderr read here,
/// line by line (split on `\r` and `\n`), into `on_line`.
pub(crate) fn stream(mut cmd: Command, on_line: &mut dyn FnMut(&str)) -> Result<GitOutput, String> {
    use std::io::Read;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(spawn_err)?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    // stderr is pumped on its own thread into a channel, so the wait below
    // can time out: a child that goes quiet forever is killed rather than
    // blocking the caller (and everything queued behind it) indefinitely.
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match stderr_pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut all: Vec<u8> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let feed =
        |bytes: &[u8], all: &mut Vec<u8>, pending: &mut Vec<u8>, on_line: &mut dyn FnMut(&str)| {
            all.extend_from_slice(bytes);
            for &b in bytes {
                if b == b'\r' || b == b'\n' {
                    if !pending.is_empty() {
                        on_line(&String::from_utf8_lossy(pending));
                        pending.clear();
                    }
                } else {
                    pending.push(b);
                }
            }
        };
    let mut stalled = false;
    loop {
        match rx.recv_timeout(STALL_TIMEOUT) {
            Ok(bytes) => feed(&bytes, &mut all, &mut pending, on_line),
            // The pump thread dropped its sender: stderr hit EOF — the
            // child is done (or close to it). Fall through to wait().
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                stalled = true;
                let _ = child.kill();
                break;
            }
        }
    }
    if !pending.is_empty() {
        on_line(&String::from_utf8_lossy(&pending));
    }
    let status = child.wait().map_err(spawn_err)?;
    let stdout = reader.join().unwrap_or_default();
    if stalled {
        return Err("The operation stopped responding and was cancelled — check the network connection and try again.".into());
    }
    Ok(GitOutput {
        status: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        // Progress redraws use \r; keep the last state of each line.
        stderr: String::from_utf8_lossy(&all)
            .split('\n')
            .map(|l| l.rsplit('\r').find(|s| !s.is_empty()).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

fn finish(result: std::io::Result<Output>) -> Result<GitOutput, String> {
    let out = result.map_err(spawn_err)?;
    Ok(GitOutput {
        status: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_repo;

    #[test]
    fn run_captures_output() {
        let (_dir, g) = temp_repo();
        let out = g.run(["rev-parse", "--is-inside-work-tree"]).unwrap();
        assert_eq!(out.stdout.trim(), "true");
    }

    #[test]
    fn error_is_last_stderr_line_cleaned() {
        let (_dir, g) = temp_repo();
        let err = g.run(["checkout", "no-such-branch"]).unwrap_err();
        assert_eq!(
            err,
            "Pathspec 'no-such-branch' did not match any file(s) known to git."
        );
    }

    #[test]
    fn error_falls_back_to_stdout() {
        let (_dir, g) = temp_repo();
        // `git commit` with nothing staged reports on stdout, not stderr.
        let out = g.try_run(["commit", "-m", "x"]).unwrap();
        assert!(!out.ok());
        assert!(
            failure_message(&out)
                .to_lowercase()
                .contains("nothing to commit")
        );
    }
}
