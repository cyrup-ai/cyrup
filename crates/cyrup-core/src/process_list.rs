//! Whether a process exists, asked of the operating system's list of processes.
//!
//! Unix has `kill(pid, 0)` for this, which also tells "exists, but is not yours" apart, and every
//! caller there uses that. Windows has nothing like it without unsafe code, so its callers ask here.
//! It is compiled and tested on every system.

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Whether `pid` runs. `None` when the list cannot be read, which is
/// the case when even this process is missing from it: that proves nothing about `pid`.
#[must_use]
pub fn is_running(pid: u32) -> Option<bool> {
    let (asked, own) = (Pid::from_u32(pid), Pid::from_u32(std::process::id()));
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[asked, own]),
        false,
        ProcessRefreshKind::nothing(),
    );
    match (system.process(asked), system.process(own)) {
        (Some(_), _) => Some(!has_ended(asked.as_u32())),
        (None, Some(_)) => Some(false),
        (None, None) => None,
    }
}

/// Whether a listed process has already ended. Windows keeps it in the list for as long as any
/// program holds a handle to it: its parent, a virus scanner, or cyrup itself.
#[cfg(windows)]
fn has_ended(pid: u32) -> bool {
    use winsafe::{HPROCESS, co, prelude::*};
    match HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, pid) {
        // A process is "signaled" once it has ended. Waiting for no time only looks.
        Ok(process) => process.WaitForSingleObject(Some(0)) == Ok(co::WAIT::OBJECT_0),
        // It left the list in the meantime. Any other error, such as a process of another user,
        // says nothing, and the list decides.
        Err(error) => error == co::ERROR::INVALID_PARAMETER,
    }
}

/// A process that has ended and was waited for is not in the list.
#[cfg(not(windows))]
fn has_ended(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::is_running;

    #[test]
    fn this_process_is_running_and_an_impossible_one_is_not() {
        assert_eq!(is_running(std::process::id()), Some(true));
        // Above every pid that Linux and macOS give out, and no multiple of 4 as on Windows.
        assert_eq!(is_running(2_147_483_647), Some(false));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_process_that_has_ended_is_not_running() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // `child` still holds a handle here, which keeps the process in the list on Windows.
        assert_eq!(is_running(pid), Some(false));
        drop(child);
    }
}
