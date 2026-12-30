//! [`Job`] — the Windows job object that holds a spawned shell and every process it starts, so that
//! all of them can be ended in one step.
//!
//! [CYRUP-DELTA] pi ends a tree on Windows with `taskkill /F /T` alone (`shell.ts:218-230`
//! @v0.87.1). `taskkill` lists the processes first and ends them one by one, so a shell that keeps
//! starting commands can start one that is not on the list. That process then keeps the shell's
//! output pipe open. Node reads pipes without blocking and does not notice; tokio reads them on a
//! blocking thread, and a runtime waits for that thread when it shuts down, so one missed process
//! stops cyrup from exiting. Processes started inside a job belong to it from the start, so ending
//! the job misses none of them.

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
};

/// A job without limits. Closing it ends nothing, so a command that the shell left in the
/// background outlives a call that finished normally, as in pi.
pub(super) struct Job(OwnedHandle);

impl Job {
    /// Put `child` in a new job. `None` when Windows refuses or the child has already been reaped;
    /// the caller then relies on `taskkill` alone.
    ///
    /// A process that the child starts before this call is not in the job. Stable Rust cannot start
    /// a process inside a job, which is why [`super::signal::send_sigkill_tree`] runs `taskkill`
    /// too.
    #[allow(unsafe_code)]
    pub(super) fn holding(child: &tokio::process::Child) -> Option<Self> {
        let process = child.raw_handle()?;
        // SAFETY: both pointers may be null (default security, no name). The result is checked
        // before it is used.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a valid handle that nothing else owns.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        // SAFETY: `job` is open, and `child` keeps `process` open for the length of this call.
        let assigned = unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), process) };
        (assigned != 0).then_some(job)
    }

    /// End every process in the job. Harmless when none is left.
    #[allow(unsafe_code)]
    pub(super) fn terminate(&self) {
        // SAFETY: the handle is open for as long as `self` lives.
        unsafe {
            TerminateJobObject(self.0.as_raw_handle(), 1);
        }
    }
}
