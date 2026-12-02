//! Finding and running ExifTool, including long-running sessions (`-stay_open`) that
//! process many photos without starting Perl again for each one.

#![allow(dead_code)] // TEMP: wired into the app in Task 6, then removed

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::Receiver;

/// A way of launching ExifTool: either an installed binary, or the copy bundled with the app,
/// which is a Perl script run by the system Perl.
#[derive(Clone, Debug)]
pub struct ExifTool {
    program: PathBuf,
    script: Option<PathBuf>,
}

impl ExifTool {
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        if let Some(script) = &self.script {
            cmd.arg(script);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: don't flash a console
        }
        cmd
    }

    /// Runs ExifTool with `args` and waits for it to finish.
    ///
    /// On Windows the arguments go through a UTF-8 argfile (`-@`), which is ExifTool's
    /// recommended way to pass non-ASCII file names there. It also avoids the command-line
    /// length limit when many photos are given at once.
    pub fn run(&self, args: &[OsString]) -> std::io::Result<Output> {
        #[cfg(windows)]
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let file = std::env::temp_dir().join(format!(
                "cantini-args-{}-{}.txt",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&file, argfile_contents(args))?;
            let out = self
                .command()
                .args(["-charset", "filename=utf8", "-@"])
                .arg(&file)
                .output();
            let _ = std::fs::remove_file(&file);
            out
        }
        #[cfg(not(windows))]
        {
            self.command().args(args).output()
        }
    }

    pub fn describe(&self) -> String {
        match &self.script {
            Some(script) => format!("bundled ExifTool ({})", script.display()),
            None => format!("ExifTool at {}", self.program.display()),
        }
    }

    fn works(&self) -> bool {
        self.command()
            .arg("-ver")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// One argument per line, as `-@` expects.
#[cfg_attr(not(windows), allow(dead_code))]
fn argfile_contents(args: &[OsString]) -> String {
    let mut out = String::new();
    for a in args {
        out.push_str(&a.to_string_lossy());
        out.push('\n');
    }
    out
}

/// Folder holding the bundled `exiftool` script and its `lib/`.
fn bundled_script() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    [
        exe_dir.join("../Resources/vendor/exiftool"), // inside a macOS .app (cargo-bundle layout)
        exe_dir.join("../Resources/exiftool"),
        exe_dir.join("exiftool"),              // next to the binary
        Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/exiftool"), // development builds
    ]
    .into_iter()
    .map(|dir| dir.join("exiftool"))
    .find(|script| script.is_file())
}

/// Prefers the bundled ExifTool so behaviour doesn't depend on what the user has installed,
/// and falls back to an installed one.
pub fn find_exiftool() -> Option<ExifTool> {
    // Windows build: exiftool.exe (with its exiftool_files folder) sits next to our own exe.
    if cfg!(windows) {
        if let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("exiftool.exe")))
            .filter(|p| p.is_file())
        {
            let tool = ExifTool { program: exe, script: None };
            if tool.works() {
                return Some(tool);
            }
        }
    }
    if let Some(script) = bundled_script() {
        for perl in ["/usr/bin/perl", "perl"] {
            let tool = ExifTool { program: perl.into(), script: Some(script.clone()) };
            if tool.works() {
                return Some(tool);
            }
        }
    }
    let installed = [
        "/opt/homebrew/bin/exiftool",
        "/usr/local/bin/exiftool",
        "/usr/bin/exiftool",
        r"C:\Windows\exiftool.exe",
        r"C:\Program Files\exiftool\exiftool.exe",
        if cfg!(windows) { "exiftool.exe" } else { "exiftool" },
    ];
    installed
        .into_iter()
        .map(|p| ExifTool { program: p.into(), script: None })
        .find(ExifTool::works)
}


/// What ExifTool printed for one command.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub stdout: String,
    pub stderr: String,
}

/// One ExifTool process kept open (`-stay_open True -@ -`) that runs commands one at a time.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Receiver<String>,
    count: u64,
}

impl ExifTool {
    /// Starts a long-running ExifTool. File names are passed as UTF-8 on every platform.
    pub fn session(&self) -> std::io::Result<Session> {
        let mut child = self
            .command()
            .args(["-stay_open", "True", "-@", "-", "-common_args", "-charset", "filename=utf8"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        // stderr is drained on its own thread so a chatty command can never fill the pipe
        // and stall ExifTool while we wait on stdout.
        let mut err = BufReader::new(child.stderr.take().expect("piped stderr"));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            while matches!(err.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
                if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                    break;
                }
                buf.clear();
            }
        });
        Ok(Session { child, stdin, stdout, stderr: rx, count: 0 })
    }
}

impl Session {
    /// Runs one command and returns its output.
    pub fn exec(&mut self, args: &[OsString]) -> std::io::Result<Reply> {
        self.count += 1;
        let marker = format!("{{ready{}}}", self.count);
        let mut cmd = String::new();
        for a in args {
            cmd.push_str(&a.to_string_lossy());
            cmd.push('\n');
        }
        // -echo4 prints the marker on stderr once the command is done, so we know where
        // this command's messages end there too.
        cmd.push_str(&format!("-echo4\n{marker}\n-execute{}\n", self.count));
        let stdin = self.stdin.as_mut().ok_or(std::io::ErrorKind::BrokenPipe)?;
        stdin.write_all(cmd.as_bytes())?;
        stdin.flush()?;

        let gone = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "ExifTool stopped");
        let mut reply = Reply::default();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if self.stdout.read_until(b'\n', &mut buf)? == 0 {
                return Err(gone());
            }
            let line = String::from_utf8_lossy(&buf);
            if line.trim_end() == marker {
                break;
            }
            reply.stdout.push_str(&line);
        }
        loop {
            let line = self.stderr.recv().map_err(|_| gone())?;
            if line.trim_end() == marker {
                break;
            }
            reply.stderr.push_str(&line);
        }
        Ok(reply)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"-stay_open\nFalse\n");
            let _ = stdin.flush();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{tempdir, tiny_tiff, tool};

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn write_and_read_back(path: &Path) {
        tiny_tiff(path);
        let mut s = tool().session().unwrap();
        let mut args = os(&["-DateTimeOriginal=2024:05:01 12:30:00", "-overwrite_original"]);
        args.push(path.into());
        let r = s.exec(&args).unwrap();
        assert!(r.stdout.contains("1 image files updated"), "{r:?}");
        let mut args = os(&["-s3", "-DateTimeOriginal"]);
        args.push(path.into());
        assert_eq!(s.exec(&args).unwrap().stdout.trim(), "2024:05:01 12:30:00");
    }

    #[test]
    fn session_runs_several_commands() {
        let mut s = tool().session().unwrap();
        for _ in 0..3 {
            let r = s.exec(&os(&["-ver"])).unwrap();
            assert!(r.stdout.trim().parse::<f64>().is_ok(), "{r:?}");
        }
    }

    #[test]
    fn session_writes_and_reads_tag() {
        write_and_read_back(&tempdir().join("a.tif"));
    }

    #[test]
    fn session_handles_unicode_paths() {
        let dir = tempdir().join("São Paulo");
        std::fs::create_dir_all(&dir).unwrap();
        write_and_read_back(&dir.join("foto 1.tif"));
    }

    #[test]
    fn session_reports_errors_on_stderr() {
        let mut s = tool().session().unwrap();
        let mut args = os(&["-s3", "-DateTimeOriginal"]);
        args.push(tempdir().join("missing.tif").into());
        let r = s.exec(&args).unwrap();
        assert!(r.stderr.contains("File not found"), "{r:?}");
        assert!(s.exec(&os(&["-ver"])).unwrap().stdout.trim().parse::<f64>().is_ok());
    }

    #[test]
    fn argfile_has_one_argument_per_line() {
        let args: Vec<OsString> = vec!["-if".into(), "not $GPSLatitude".into(), "São Paulo/foto.dng".into()];
        assert_eq!(argfile_contents(&args), "-if\nnot $GPSLatitude\nSão Paulo/foto.dng\n");
    }

    #[cfg(unix)]
    #[test]
    fn bundled_exiftool_is_found_and_runs() {
        let script = bundled_script().expect("vendor/exiftool/exiftool should exist");
        let tool = ExifTool { program: "/usr/bin/perl".into(), script: Some(script) };
        assert!(tool.works());
    }

}
