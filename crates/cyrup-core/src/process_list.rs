//! Whether a process exists, asked of the operating system's list of processes.
//!
//! Unix has `kill(pid, 0)` for this, which also tells "exists, but is not yours" apart, and every
//! caller there uses that. Windows has nothing like it without unsafe code, so its callers ask here.
//! It is compiled and tested on every system.

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Whether `pid` is in the list of running processes. `None` when the list cannot be read, which is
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
        (Some(_), _) => Some(true),
        (None, Some(_)) => Some(false),
        (None, None) => None,
    }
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
        // The handle is closed first: Windows keeps an ended process while one is open.
        drop(child);
        assert_eq!(is_running(pid), Some(false));
    }
}
