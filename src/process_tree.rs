//! Per-command process containment. Only this owner may signal or reap the child.

use std::io;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::{
    io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    process::CommandExt as _,
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    },
};

const CLEANUP_TIMEOUT: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeOwnership {
    Owned,
    Inherited,
}

#[derive(Debug)]
pub(crate) struct IsolationFailure {
    pub(crate) error: io::Error,
    pub(crate) cleanup: Option<io::Error>,
}

impl std::fmt::Display for IsolationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.error)?;
        if let Some(cleanup) = &self.cleanup {
            write!(formatter, "; cleanup failed: {cleanup}")?;
        }
        Ok(())
    }
}

impl std::error::Error for IsolationFailure {}

impl From<IsolationFailure> for io::Error {
    fn from(failure: IsolationFailure) -> Self {
        io::Error::new(failure.error.kind(), failure)
    }
}

impl TreeOwnership {
    pub(crate) fn configure(self, command: &mut Command) {
        if self == Self::Owned {
            #[cfg(unix)]
            command.process_group(0);
            #[cfg(windows)]
            command.creation_flags(CREATE_SUSPENDED);
        }
    }

    /// Takes responsibility for the exact child even if Job setup or resume fails.
    /// Call immediately after spawning the command configured with this ownership.
    pub(crate) fn attach(self, child: Child) -> Result<ProcessTree, IsolationFailure> {
        let tree = ProcessTree {
            child: Some(child),
            containment: None,
        };
        if self == Self::Inherited {
            return Ok(tree);
        }
        #[cfg(unix)]
        {
            let mut tree = tree;
            tree.containment = Some(tree.child_mut().id() as libc::pid_t);
            Ok(tree)
        }
        #[cfg(windows)]
        {
            tree.attach_suspended_child(kill_on_close_job(), resume_suspended_child)
        }
    }
}

pub(crate) struct ProcessTree {
    // Taken only in Drop when an unusually slow child needs a background reaper.
    child: Option<Child>,
    #[cfg(unix)]
    containment: Option<libc::pid_t>,
    #[cfg(windows)]
    containment: Option<OwnedHandle>,
}

impl ProcessTree {
    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("process owner is live")
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child_mut().stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child_mut().stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child_mut().stderr.take()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn id(&self) -> u32 {
        self.child.as_ref().expect("process owner is live").id()
    }

    /// A Unix group leader must remain waitable until the last group signal.
    pub(crate) fn exited(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        if self.containment.is_some() {
            return child_exited_without_reaping(self.child_mut());
        }
        Ok(self.child_mut().try_wait()?.is_some())
    }

    /// Retires the containment address before any reap. Always handles the primary
    /// too, since a wrapper can leave its original process group.
    pub(crate) fn terminate(&mut self) -> io::Result<()> {
        let tree_result = self.terminate_containment();
        let child = self.child_mut();
        let exact_result = match child.try_wait() {
            Ok(Some(_)) => Ok(()),
            Ok(None) => child.kill().or_else(|error| match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                _ => Err(error),
            }),
            Err(error) => Err(error),
        };
        with_cleanup(tree_result, exact_result)
    }

    /// Waits only after the containment has been retired. Drop takes over an
    /// unusually slow reap without conflating a queued reap with a successful one.
    pub(crate) fn reap(&mut self) -> io::Result<ExitStatus> {
        if self.containment.is_some() {
            return Err(io::Error::other("cannot reap before containment cleanup"));
        }
        let deadline = Instant::now() + CLEANUP_TIMEOUT;
        loop {
            if let Some(status) = self.child_mut().try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "primary child was not reaped within the cleanup deadline",
                ));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub(crate) fn terminate_and_reap(&mut self) -> io::Result<ExitStatus> {
        let terminated = self.terminate();
        let reaped = self.reap();
        match terminated {
            Ok(()) => reaped,
            Err(error) => with_cleanup(Err(error), reaped.map(drop)),
        }
    }

    #[cfg(unix)]
    fn terminate_containment(&mut self) -> io::Result<()> {
        let Some(group) = self.containment.take() else {
            return Ok(());
        };
        // SAFETY: the group is the owned child's original PID, which has not been
        // reaped. No other caller holds a signalling target for this group.
        if unsafe { libc::kill(-group, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        // Darwin can return EPERM for a group containing only its zombie leader.
        #[cfg(target_vendor = "apple")]
        if error.raw_os_error() == Some(libc::EPERM)
            && child_exited_without_reaping(self.child_mut())?
        {
            return Ok(());
        }
        Err(error)
    }

    #[cfg(windows)]
    fn attach_suspended_child(
        mut self,
        job: io::Result<OwnedHandle>,
        resume: impl FnOnce(&Child) -> io::Result<()>,
    ) -> Result<Self, IsolationFailure> {
        let isolated = job.and_then(|job| {
            // SAFETY: both owned handles remain open during assignment.
            if unsafe {
                AssignProcessToJobObject(job.as_raw_handle(), self.child_mut().as_raw_handle())
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.containment = Some(job);
            resume(self.child_mut())
        });
        match isolated {
            Ok(()) => Ok(self),
            Err(error) => Err(IsolationFailure {
                error,
                cleanup: self.terminate_and_reap().err(),
            }),
        }
    }

    #[cfg(windows)]
    fn terminate_containment(&mut self) -> io::Result<()> {
        let Some(job) = self.containment.take() else {
            return Ok(());
        };
        // SAFETY: this owner exclusively holds the Job until this call returns.
        if unsafe { TerminateJobObject(job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        let _ = self.terminate();
        let Some(mut child) = self.child.take() else {
            return;
        };
        if !matches!(child.try_wait(), Ok(Some(_))) {
            // Abnormal or failed cleanup. Ownership passes to the reaper, with
            // no remaining group address and no join on the caller's path.
            let _ = thread::Builder::new()
                .name("child-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

pub(crate) fn with_cleanup<T>(result: io::Result<T>, cleanup: io::Result<()>) -> io::Result<T> {
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => Err(io::Error::new(
            error.kind(),
            format!("{error}; additional cleanup failure: {cleanup}"),
        )),
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (result, Ok(())) => result,
    }
}

#[cfg(unix)]
fn child_exited_without_reaping(child: &Child) -> io::Result<bool> {
    loop {
        // SAFETY: siginfo_t is an output buffer. Zeroing gives the WNOHANG
        // no-event case a zero si_pid on the supported platforms.
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        // SAFETY: the caller exclusively owns the child. WNOWAIT leaves its
        // numeric identity reserved until the owner completes group cleanup.
        if unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
        {
            // SAFETY: waitid initialized the buffer for the child event.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(windows)]
fn owned_handle(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers transfer a newly opened kernel handle requiring CloseHandle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

#[cfg(windows)]
pub(crate) fn kill_on_close_job() -> io::Result<OwnedHandle> {
    // SAFETY: null parameters request an unnamed job with default security.
    let job = owned_handle(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: job is open and limits is initialized with the exact requested size.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

#[cfg(windows)]
fn resume_suspended_child(child: &Child) -> io::Result<()> {
    // SAFETY: snapshot contains thread IDs; ownership is transferred on success.
    let snapshot = owned_handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..THREADENTRY32::default()
    };
    // SAFETY: snapshot and correctly sized writable entry outlive enumeration.
    let mut valid = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while valid != 0 {
        if entry.th32OwnerProcessID == child.id() {
            // The process was created suspended and has not executed user code.
            // SAFETY: entry identifies its primary thread; request only resume access.
            let thread =
                owned_handle(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) })?;
            // SAFETY: thread remains open and grants THREAD_SUSPEND_RESUME.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        // SAFETY: snapshot and entry remain live for the next record.
        valid = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES as i32) {
        return Err(error);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "suspended primary thread not found",
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::AsHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[test]
    fn isolation_failures_reap_the_suspended_child_before_and_after_job_assignment() {
        for fail_assignment in [true, false] {
            let mut command = Command::new("cmd.exe");
            command.args(["/D", "/C", "exit 0"]);
            TreeOwnership::Owned.configure(&mut command);
            let child = command.spawn().unwrap();
            let witness = child.as_handle().try_clone_to_owned().unwrap();
            let job = if fail_assignment {
                // A process handle cannot name a Job. Exercise genuine failed assignment.
                child.as_handle().try_clone_to_owned()
            } else {
                kill_on_close_job()
            };
            let tree = ProcessTree {
                child: Some(child),
                containment: None,
            };
            let failure = tree
                .attach_suspended_child(job, |_| {
                    assert!(!fail_assignment, "resume must follow successful assignment");
                    Err(io::Error::other("injected resume failure"))
                })
                .err()
                .unwrap();
            assert!(failure.cleanup.is_none(), "{failure}");
            assert_eq!(
                failure.error.to_string() == "injected resume failure",
                !fail_assignment
            );
            // SAFETY: witness independently owns a handle to this exact child.
            assert_eq!(
                unsafe { WaitForSingleObject(witness.as_raw_handle(), 0) },
                WAIT_OBJECT_0
            );
        }
    }
}
