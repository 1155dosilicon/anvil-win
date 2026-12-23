//! Running child processes with captured output and a timeout.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Captured {
    /// `None` if the process was killed after the timeout.
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    /// The process was killed because [`RunOptions::cancel`] was set.
    pub cancelled: bool,
}

impl Captured {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }

    pub fn timed_out(&self) -> bool {
        self.status.is_none() && !self.cancelled
    }

    /// First non-empty line of stdout, falling back to stderr.
    pub fn first_line(&self) -> Option<String> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    }

    /// Short human-readable failure description.
    pub fn describe_failure(&self) -> String {
        let status = match self.status {
            None if self.cancelled => "cancelled".to_string(),
            None => format!("timed out after {:.0}s", self.elapsed.as_secs_f64()),
            Some(s) => match s.code() {
                Some(c) => format!("exit code {c}"),
                None => "terminated by a signal".to_string(),
            },
        };
        let tail = tail_lines(
            if self.stderr.trim().is_empty() {
                &self.stdout
            } else {
                &self.stderr
            },
            8,
        );
        if tail.is_empty() {
            status
        } else {
            format!("{status}: {tail}")
        }
    }
}

/// Last `n` non-empty lines of `text`, joined with ` | `.
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

/// Kill `child` **and its descendants** (best effort), then the child itself.
///
/// Uses `taskkill /F /T /PID <pid>` to walk the Windows process tree (it must
/// run while the child is still alive, so it comes before `Child::kill`).
///
/// Grandchildren matter: they inherit the stdout/stderr pipes, and a surviving
/// one would block the output readers long after the timeout.
pub fn kill_tree(child: &mut Child) -> io::Result<()> {
    let pid = child.id().to_string();
    let system_taskkill = std::env::var_os("SystemRoot")
        .map(|root| std::path::Path::new(&root).join("System32").join("taskkill.exe"))
        .filter(|p| p.is_file());
    let mut taskkill = Command::new(system_taskkill.unwrap_or_else(|| "taskkill".into()));
    let _ = taskkill
        .args(["/F", "/T", "/PID", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match child.kill() {
        // Already exited (e.g. killed with its tree above).
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

/// A Windows Job Object holding a child and every process it starts.
///
/// `taskkill /T` only follows live parent links: a grandchild whose parent already
/// exited (an orphan) survives it, and agents running programs in a loop pile them up.
/// Terminating the job reaches the orphans too. The job starts with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`:
/// - `BREAKAWAY_OK` keeps `CREATE_BREAKAWAY_FROM_JOB` working for tools that spawn
///   detached helpers;
/// - `KILL_ON_JOB_CLOSE` kills the whole tree if Anvil itself is forcefully terminated;
/// - [`ChildJob::release`] lifts `KILL_ON_JOB_CLOSE` after a *normal* exit so processes
///   a program deliberately left running survive.
pub struct ChildJob(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: Win32 kernel object handles are process-wide and safe to move or share across
// threads; `CloseHandle` is called at most once when `ChildJob` is consumed or dropped.
unsafe impl Send for ChildJob {}
unsafe impl Sync for ChildJob {}

impl ChildJob {
    fn set_limits(job: windows_sys::Win32::Foundation::HANDLE, flags: u32) -> bool {
        use windows_sys::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        };
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid (plain integers);
        // the pointer and size describe that local for the duration of the call.
        unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = flags;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
        }
    }

    /// `None` if the job cannot be created or the child cannot join it (the caller then
    /// falls back to [`kill_tree`]).
    pub fn for_child(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: plain Win32 calls with valid arguments; the job handle is owned by `ChildJob`
        // (closed in `release`/`Drop`) and the process handle is borrowed from the live `Child`.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            if !Self::set_limits(job, flags) || AssignProcessToJobObject(job, child.as_raw_handle() as _) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(ChildJob(job))
        }
    }

    /// Kill every process in the job; `true` on success.
    pub fn terminate(&self) -> bool {
        if self.0.is_null() {
            return false;
        }
        // SAFETY: `self.0` is a live job handle owned by `self`.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) != 0 }
    }

    /// Lift `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and close the handle so processes
    /// intentionally left running after a normal exit survive.
    pub fn release(mut self) {
        use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if !self.0.is_null() {
            let _ = Self::set_limits(self.0, JOB_OBJECT_LIMIT_BREAKAWAY_OK);
            // SAFETY: `self.0` is owned by `self`, closed once, and nulled so `Drop` is a no-op.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

impl Drop for ChildJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a job handle owned by `self`, closed exactly once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Stop `child` with everything it started: the whole [`ChildJob`] when there is one,
/// [`kill_tree`] otherwise (or if terminating the job failed).
fn stop(child: &mut Child, job: Option<&ChildJob>) {
    if job.is_some_and(ChildJob::terminate) {
        let _ = child.kill();
    } else {
        let _ = kill_tree(child);
    }
}

/// How long the output readers may keep running once the child has exited
/// (or been killed). A detached grandchild that inherited the pipes would
/// otherwise keep them open – and block the caller – indefinitely.
const READER_GRACE: Duration = Duration::from_secs(5);

/// Bytes kept from the start of each output stream.
pub const CAPTURE_HEAD_BYTES: usize = 16 << 20;
/// Bytes kept from the end of each output stream (errors and summaries come last).
pub const CAPTURE_TAIL_BYTES: usize = 16 << 20;

/// Output of one stream, bounded: the first [`CAPTURE_HEAD_BYTES`] and the last
/// [`CAPTURE_TAIL_BYTES`] are kept, the middle is dropped. A program printing in a
/// loop until its timeout can therefore not exhaust the memory of the caller (the
/// MCP server).
#[derive(Debug, Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    omitted: u64,
    head_limit: usize,
    tail_limit: usize,
}

impl Capture {
    fn new(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head_limit,
            tail_limit,
            ..Self::default()
        }
    }

    fn push(&mut self, mut data: &[u8]) {
        if self.head.len() < self.head_limit {
            let take = data.len().min(self.head_limit - self.head.len());
            self.head.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        if data.is_empty() {
            return;
        }
        self.tail.extend_from_slice(data);
        // Trim in batches (at twice the limit) so the copy is amortised.
        if self.tail.len() > self.tail_limit.saturating_mul(2).max(1) {
            let cut = self.tail.len() - self.tail_limit;
            self.tail.drain(..cut);
            self.omitted += cut as u64;
        }
    }

    fn text(&self) -> String {
        let mut tail = self.tail.as_slice();
        let omitted = self.omitted + tail.len().saturating_sub(self.tail_limit) as u64;
        if omitted == 0 {
            let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len());
            bytes.extend_from_slice(&self.head);
            bytes.extend_from_slice(tail);
            return decode_output(&bytes);
        }
        tail = &tail[tail.len().saturating_sub(self.tail_limit)..];
        // The cut may split a UTF-8 sequence: drop its continuation bytes.
        let skip = tail.iter().take(3).take_while(|b| (0x80..0xC0).contains(*b)).count();
        let mut text = decode_output(&self.head);
        text.push_str(&format!("\n...[anvil: {omitted} bytes of output omitted]...\n"));
        text.push_str(&decode_output(&tail[skip..]));
        text
    }

    /// The last `max` bytes (for progress ticks, without copying everything).
    fn last_bytes(&self, max: usize) -> String {
        let src = if self.tail.is_empty() { &self.head } else { &self.tail };
        String::from_utf8_lossy(&src[src.len().saturating_sub(max)..]).into_owned()
    }
}

type SharedBuf = Arc<Mutex<Capture>>;

/// Program output as text: UTF-8 when it is valid UTF-8 (a sequence cut at the end is
/// tolerated), otherwise the system ANSI code page that programs without a UTF-8
/// manifest print in (narrow `argv`, localized CRT and OS messages).
fn decode_output(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(e) if e.error_len().is_none() => String::from_utf8_lossy(bytes).into_owned(),
        Err(_) => system_ansi_code_page()
            .and_then(|cp| decode_code_page(bytes, cp))
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// ANSI code page of the system locale. `GetACP()` is not used: `anvil.exe` has a UTF-8
/// `activeCodePage` manifest, so its own ANSI code page is 65001 whatever the system's.
/// `None` for UTF-8 and Unicode-only locales.
fn system_ansi_code_page() -> Option<u32> {
    system_code_page(windows_sys::Win32::Globalization::LOCALE_IDEFAULTANSICODEPAGE)
}

/// Code page `kind` (`LOCALE_IDEFAULT*CODEPAGE`) of the system locale.
fn system_code_page(kind: u32) -> Option<u32> {
    use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_NAME_SYSTEM_DEFAULT, LOCALE_RETURN_NUMBER};
    let mut cp: u32 = 0;
    // SAFETY: with LOCALE_RETURN_NUMBER the buffer receives one u32, i.e. two UTF-16 units.
    let n = unsafe {
        GetLocaleInfoEx(
            LOCALE_NAME_SYSTEM_DEFAULT,
            kind | LOCALE_RETURN_NUMBER,
            std::ptr::from_mut(&mut cp).cast(),
            2,
        )
    };
    (n > 0 && cp != 0 && cp != 65001).then_some(cp)
}

/// Undo UTF-8 text that a console decoded with the system OEM code page (`├®` back to `é`).
/// LLDB runs the program in a pseudoconsole, which reads its UTF-8 output that way.
pub fn repair_console_mojibake(text: &str) -> String {
    use windows_sys::Win32::Globalization::LOCALE_IDEFAULTCODEPAGE;
    match system_code_page(LOCALE_IDEFAULTCODEPAGE) {
        Some(cp) if !text.is_ascii() => repair_mojibake(text, cp),
        _ => text.to_string(),
    }
}

/// Every run of non-ASCII characters whose `cp` bytes are valid UTF-8 is replaced by that
/// text. Correct text is kept: its `cp` bytes are practically never valid UTF-8.
fn repair_mojibake(text: &str, cp: u32) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| !c.is_ascii()) {
        let (ascii, tail) = rest.split_at(start);
        let (run, after) = tail.split_at(tail.find(|c: char| c.is_ascii()).unwrap_or(tail.len()));
        out.push_str(ascii);
        match encode_code_page(run, cp).and_then(|bytes| String::from_utf8(bytes).ok()) {
            Some(fixed) => out.push_str(&fixed),
            None => out.push_str(run),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` encoded with Windows code page `cp`; `None` if it has characters `cp` lacks.
fn encode_code_page(text: &str, cp: u32) -> Option<Vec<u8>> {
    use windows_sys::Win32::Globalization::{WideCharToMultiByte, WC_NO_BEST_FIT_CHARS};
    let wide: Vec<u16> = text.encode_utf16().collect();
    let len = i32::try_from(wide.len()).ok().filter(|n| *n > 0)?;
    // No supported code page needs more than 4 bytes per UTF-16 unit.
    let mut bytes = vec![0u8; wide.len().checked_mul(4)?];
    let capacity = i32::try_from(bytes.len()).ok()?;
    let mut lossy = 0;
    // SAFETY: `wide` is valid for `len` units and `bytes` for `capacity` bytes.
    let written = unsafe {
        WideCharToMultiByte(
            cp,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            bytes.as_mut_ptr(),
            capacity,
            std::ptr::null(),
            &mut lossy,
        )
    };
    if written <= 0 || lossy != 0 {
        return None;
    }
    bytes.truncate(written as usize);
    Some(bytes)
}

/// `bytes` decoded with Windows code page `cp` (`MultiByteToWideChar`).
fn decode_code_page(bytes: &[u8], cp: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes; a null output buffer queries the length.
    let units = unsafe { MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if units <= 0 {
        return None;
    }
    let mut wide = vec![0u16; units as usize];
    // SAFETY: `wide` holds exactly `units` UTF-16 units.
    let written = unsafe { MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), units) };
    (written > 0).then(|| String::from_utf16_lossy(&wide[..written as usize]))
}

/// Drain `pipe` on a background thread into a shared buffer; `done` fires at EOF.
fn pump(pipe: Option<Box<dyn Read + Send>>, done: mpsc::Sender<()>) -> SharedBuf {
    let buf: SharedBuf = Arc::new(Mutex::new(Capture::new(CAPTURE_HEAD_BYTES, CAPTURE_TAIL_BYTES)));
    let sink = Arc::clone(&buf);
    thread::spawn(move || {
        if let Some(mut p) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = done.send(());
    });
    buf
}

fn snapshot(buf: &SharedBuf) -> String {
    buf.lock().unwrap_or_else(|e| e.into_inner()).text()
}

fn snapshot_tail(buf: &SharedBuf) -> String {
    buf.lock().unwrap_or_else(|e| e.into_inner()).last_bytes(4096)
}

/// Spawn `cmd` with stdin closed and stdout/stderr captured; kill the child and every
/// process it started (orphans included, via a Windows Job Object) after `timeout`.
pub fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Captured> {
    run_captured(cmd, &RunOptions::new(timeout))
}

/// Callback invoked about every [`RunOptions::tick_every`] while the child runs,
/// with the elapsed time and the last non-empty output line so far.
pub type TickFn<'a> = &'a (dyn Fn(Duration, &str) + Sync);

/// Options for [`run_captured`].
pub struct RunOptions<'a> {
    /// Kill the process tree after this long.
    pub timeout: Duration,
    /// Kill the process tree as soon as this flag becomes `true` (the result
    /// then reports [`Captured::cancelled`]).
    pub cancel: Option<&'a AtomicBool>,
    /// Bytes written to the child's stdin (closed afterwards); `None` = no stdin.
    pub stdin: Option<&'a [u8]>,
    /// Progress callback (see [`TickFn`]).
    pub on_tick: Option<TickFn<'a>>,
    pub tick_every: Duration,
}

impl<'a> RunOptions<'a> {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            cancel: None,
            stdin: None,
            on_tick: None,
            tick_every: Duration::from_secs(2),
        }
    }
}

/// Last non-empty line of `text` (trimmed).
pub fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("")
}

/// Like [`run_with_timeout`], with optional cancellation, stdin input and a progress callback.
pub fn run_captured(cmd: &mut Command, opts: &RunOptions<'_>) -> io::Result<Captured> {
    let started = Instant::now();
    let timeout = opts.timeout;
    cmd.stdin(if opts.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let job = ChildJob::for_child(&child);

    if let (Some(input), Some(mut pipe)) = (opts.stdin, child.stdin.take()) {
        let input = input.to_vec();
        // A writer thread: a child that never reads must not block us on a full pipe.
        thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(&input);
        });
    }

    let (done_tx, done_rx) = mpsc::channel();
    let out = pump(
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        done_tx.clone(),
    );
    let err = pump(
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        done_tx,
    );

    let deadline = started + timeout;
    let mut next_tick = started + opts.tick_every;
    let mut cancelled = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if opts.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            cancelled = true;
            stop(&mut child, job.as_ref());
            let _ = child.wait();
            break None;
        }
        let now = Instant::now();
        if now >= deadline {
            stop(&mut child, job.as_ref());
            let _ = child.wait();
            break None;
        }
        if let Some(tick) = opts.on_tick {
            if now >= next_tick {
                next_tick = now + opts.tick_every;
                // Prefer stderr (cargo/cmake progress), then stdout (ninja `[n/m]`).
                let err_text = snapshot_tail(&err);
                let line = match last_line(&err_text) {
                    "" => snapshot_tail(&out),
                    l => l.to_string(),
                };
                tick(now - started, last_line(&line));
            }
        }
        thread::sleep(Duration::from_millis(10));
    };

    // Both readers normally hit EOF right away; never wait on them forever.
    let readers_deadline = Instant::now() + READER_GRACE;
    for _ in 0..2 {
        let left = readers_deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }

    // On a normal exit, lift KILL_ON_JOB_CLOSE so intentionally detached processes survive.
    if status.is_some() {
        if let Some(job) = job {
            job.release();
        }
    }

    Ok(Captured {
        status,
        stdout: snapshot(&out),
        stderr: snapshot(&err),
        elapsed: started.elapsed(),
        cancelled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_is_bounded_and_keeps_head_and_tail() {
        let mut c = Capture::new(8, 8);
        c.push(b"0123");
        assert_eq!(c.text(), "0123");
        c.push(b"4567ab");
        assert_eq!(c.text(), "01234567ab", "nothing dropped below the limits");
        for _ in 0..1000 {
            c.push(b"xxxxxxxx");
        }
        c.push(b"THE-END!");
        assert!(c.head.len() + c.tail.len() <= 8 + 16, "bounded: {c:?}");
        let text = c.text();
        assert!(text.starts_with("01234567\n...[anvil: "), "{text}");
        assert!(text.ends_with("]...\nTHE-END!"), "{text}");
        assert!(
            text.contains(&format!("{} bytes of output omitted", 2 + 8000)),
            "{text}"
        );
        assert_eq!(c.last_bytes(4), "END!");
    }

    #[test]
    fn tail_keeps_last_lines() {
        assert_eq!(tail_lines("a\n\nb\nc\n", 2), "b | c");
        assert_eq!(tail_lines("", 3), "");
    }

    #[test]
    fn console_mojibake_is_repaired_and_correct_text_kept() {
        for (cp, original) in [(850, "linha é: ação €"), (437, "olá, 日本"), (850, "ascii")] {
            let garbled = decode_code_page(original.as_bytes(), cp).unwrap();
            assert_eq!(repair_mojibake(&garbled, cp), original, "cp{cp}: {garbled}");
        }
        // Paths that LLDB itself prints correctly share the transcript with garbled output.
        assert_eq!(repair_mojibake("C:\\ção\\á.exe ├®", 850), "C:\\ção\\á.exe é");
        assert_eq!(repair_mojibake("日本 é", 850), "日本 é");
    }

    #[test]
    fn non_utf8_output_is_decoded_with_the_ansi_code_page() {
        // "ação" in Windows-1252, as a program without a UTF-8 manifest prints its argv.
        let cp1252 = b"<a\xe7\xe3o>";
        assert_eq!(decode_code_page(cp1252, 1252).as_deref(), Some("<a\u{e7}\u{e3}o>"));
        assert_eq!(decode_code_page(b"", 1252).as_deref(), Some(""));
        if system_ansi_code_page() == Some(1252) {
            assert_eq!(decode_output(cp1252), "<a\u{e7}\u{e3}o>");
        }
        assert!(!decode_output(cp1252).contains('\u{fffd}') || system_ansi_code_page().is_none());

        // Valid UTF-8 is kept, and so is a UTF-8 sequence cut at the end.
        assert_eq!(decode_output("a\u{e7}\u{e3}o".as_bytes()), "a\u{e7}\u{e3}o");
        assert_eq!(decode_output(b"ok \xc3"), "ok \u{fffd}");

        // Head/tail cuts in the middle of a UTF-8 sequence do not switch to the code page.
        let mut c = Capture::new(3, 5);
        c.push("\u{e3}\u{e3}".as_bytes()); // 4 bytes: head keeps 3, cutting the second char
        for _ in 0..10 {
            c.push("\u{e7}\u{e7}\u{e7}".as_bytes());
        }
        // The tail keeps the last 5 bytes, starting with a continuation byte.
        let text = c.text();
        assert!(text.starts_with('\u{e3}'), "{text}");
        assert!(text.ends_with("\u{e7}\u{e7}"), "{text}");
        assert!(!text.contains('\u{c3}'), "decoded as a code page: {text}");
    }

    #[test]
    fn captures_output_of_a_real_process() {
        // `cargo` is guaranteed to exist while running `cargo test`.
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = run_with_timeout(Command::new(cargo).arg("--version"), Duration::from_secs(60)).unwrap();
        assert!(out.success(), "{}", out.describe_failure());
        assert!(out.first_line().unwrap().starts_with("cargo "));
    }

    /// The direct child spawns a long-lived grandchild that inherits the
    /// output pipes; without a tree kill the readers would block ~30 s.
    #[test]
    fn timeout_kills_the_whole_process_tree() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1 & echo done"]);
        let out = run_with_timeout(&mut cmd, Duration::from_millis(700)).unwrap();
        assert!(out.timed_out());
        assert!(!out.stdout.contains("done"));
        assert!(
            out.elapsed < Duration::from_secs(15),
            "process tree survived the timeout: {:?}",
            out.elapsed
        );
    }

    #[test]
    fn cancel_flag_kills_the_process_and_stdin_is_fed() {
        let flag = AtomicBool::new(false);
        let ticks = std::sync::atomic::AtomicUsize::new(0);
        let tick = |_: Duration, _: &str| {
            if ticks.fetch_add(1, Ordering::Relaxed) >= 1 {
                flag.store(true, Ordering::Relaxed);
            }
        };
        let mut opts = RunOptions::new(Duration::from_secs(60));
        opts.cancel = Some(&flag);
        opts.on_tick = Some(&tick);
        opts.tick_every = Duration::from_millis(100);
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 30 127.0.0.1"]);
        let out = run_captured(&mut cmd, &opts).unwrap();
        assert!(out.cancelled && !out.timed_out() && !out.success());
        assert!(out.elapsed < Duration::from_secs(15), "{:?}", out.elapsed);
        assert_eq!(out.describe_failure().split(':').next(), Some("cancelled"));

        let mut opts = RunOptions::new(Duration::from_secs(60));
        opts.stdin = Some(b"hello from stdin\r\n");
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "more"]);
        let out = run_captured(&mut cmd, &opts).unwrap();
        assert!(out.success(), "{}", out.describe_failure());
        assert!(out.stdout.contains("hello from stdin"), "{:?}", out.stdout);
    }

    /// `parent.cmd` starts `orphan.cmd`, which starts `tick.cmd` in the background and
    /// exits at once: `tick.cmd` is an orphan (no live parent), out of `taskkill /T`'s
    /// reach. After the timeout it must stop appending to `ticks.txt`.
    #[test]
    fn timeout_kills_orphaned_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let ticks = p.join("ticks.txt");
        std::fs::write(
            p.join("tick.cmd"),
            "@echo off\r\n:loop\r\necho x>>\"%~dp0ticks.txt\"\r\nping -n 2 127.0.0.1 >NUL\r\ngoto loop\r\n",
        )
        .unwrap();
        std::fs::write(
            p.join("orphan.cmd"),
            "@echo off\r\nstart \"\" /B cmd /C \"%~dp0tick.cmd\" >NUL 2>NUL\r\nexit /B 0\r\n",
        )
        .unwrap();
        std::fs::write(
            p.join("parent.cmd"),
            "@echo off\r\ncmd /C \"%~dp0orphan.cmd\"\r\nping -n 60 127.0.0.1 >NUL\r\n",
        )
        .unwrap();
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(p.join("parent.cmd")).current_dir(p);
        let out = run_with_timeout(&mut cmd, Duration::from_millis(2500)).unwrap();
        assert!(out.timed_out(), "{}", out.describe_failure());
        assert!(ticks.is_file(), "the orphan never ran: the test proves nothing");
        std::thread::sleep(Duration::from_millis(500));
        let before = std::fs::metadata(&ticks).unwrap().len();
        std::thread::sleep(Duration::from_millis(2500));
        let after = std::fs::metadata(&ticks).unwrap().len();
        assert_eq!(before, after, "orphaned grandchild survived the timeout");
    }

    /// The child exits at once but leaves a background grandchild holding the
    /// output pipes: the call must return shortly, with the output so far.
    #[test]
    fn lingering_grandchild_does_not_block_after_exit() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo started & start /B ping -n 30 127.0.0.1 >NUL"]);
        let out = run_with_timeout(&mut cmd, Duration::from_secs(60)).unwrap();
        assert!(out.success(), "{}", out.describe_failure());
        assert!(out.stdout.contains("started"), "{:?}", out.stdout);
        assert!(
            out.elapsed < Duration::from_secs(15),
            "blocked on inherited pipes: {:?}",
            out.elapsed
        );
    }
}
