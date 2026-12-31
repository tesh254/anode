//! Scoped cancellation applies only on the worker which owns the child.
use std::{
    cell::{Cell, RefCell},
    io::{self, Read},
    process::{Child, Command, Output, Stdio},
    sync::Mutex,
    time::Duration,
};
type Check = Box<dyn Fn() -> Result<(), String>>;
thread_local! {static CHECK:RefCell<Option<Check>>=Default::default();}
pub(crate) fn scope<T>(
    check: impl Fn() -> Result<(), String> + 'static,
    work: impl FnOnce() -> T,
) -> T {
    CHECK.with(|c| c.replace(Some(Box::new(check))));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CHECK.with(|c| c.replace(None));
        }
    }
    let _reset = Reset;
    work()
}
/// Processes that relay a program running on a board. Nothing is lost by ending
/// one, unlike a flash, so these must not outlive the host and keep its port.
static PROGRAMS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
thread_local! {static RUNS_PROGRAM: Cell<bool> = const { Cell::new(false) };}
/// Mark every process `work` starts on this thread as one of those.
pub(crate) fn as_program<T>(work: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RUNS_PROGRAM.with(|p| p.set(false));
        }
    }
    RUNS_PROGRAM.with(|p| p.set(true));
    let _reset = Reset;
    work()
}
pub(crate) struct Tracked(u32);
impl Drop for Tracked {
    fn drop(&mut self) {
        let mut programs = PROGRAMS.lock().unwrap_or_else(|e| e.into_inner());
        programs.retain(|pid| *pid != self.0);
    }
}
pub(crate) fn track(child: &Child) -> Option<Tracked> {
    RUNS_PROGRAM.with(|p| p.get()).then(|| {
        let mut programs = PROGRAMS.lock().unwrap_or_else(|e| e.into_inner());
        programs.push(child.id());
        Tracked(child.id())
    })
}
pub(crate) fn end_programs() {
    #[cfg(unix)]
    for pid in PROGRAMS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        // Each child leads its own process group.
        unsafe {
            libc::kill(-(*pid as i32), libc::SIGKILL);
        }
    }
}
pub(crate) fn check() -> Result<(), String> {
    CHECK.with(|c| c.borrow().as_ref().map(|f| f()).unwrap_or(Ok(())))
}
pub(crate) fn kill(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
}
fn drain(mut r: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > limit {
            out.drain(..out.len() - limit);
        }
    }
    Ok(out)
}
pub(crate) fn output(cmd: &mut Command, limit: usize) -> io::Result<Output> {
    check().map_err(io::Error::other)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    std::thread::scope(|s| {
        let a = s.spawn(move || drain(out, limit));
        let b = s.spawn(move || drain(err, limit));
        let status = loop {
            if let Err(e) = check() {
                kill(&mut child);
                child.wait()?;
                return Err(io::Error::other(e));
            }
            if let Some(st) = child.try_wait()? {
                break st;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        Ok(Output {
            status,
            stdout: a.join().unwrap()?,
            stderr: b.join().unwrap()?,
        })
    })
}
