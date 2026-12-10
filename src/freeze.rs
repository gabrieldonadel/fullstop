//! Suspend and resume one process. Returns true when the OS accepted the request.

#[cfg(unix)]
pub fn set_frozen(pid: u32, frozen: bool) -> bool {
    let sig = if frozen { libc::SIGSTOP } else { libc::SIGCONT };
    // SAFETY: kill() has no memory-safety preconditions.
    unsafe { libc::kill(pid as libc::pid_t, sig) == 0 }
}

#[cfg(windows)]
pub fn set_frozen(pid: u32, frozen: bool) -> bool {
    use core::ffi::c_void;
    // ponytail: NtSuspendProcess is undocumented but stable since XP and is what
    // Process Explorer uses. Move to job objects if Microsoft removes it.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: *mut c_void) -> i32;
        fn NtResumeProcess(process: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    // SAFETY: the handle is checked for null and closed before return.
    unsafe {
        let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if handle.is_null() {
            return false;
        }
        let status = if frozen { NtSuspendProcess(handle) } else { NtResumeProcess(handle) };
        CloseHandle(handle);
        status >= 0
    }
}

/// Ends one process. Returns true when the OS accepted the request.
#[cfg(unix)]
pub fn terminate(pid: u32) -> bool {
    // SAFETY: kill() has no memory-safety preconditions.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) == 0 }
}

#[cfg(windows)]
pub fn terminate(pid: u32) -> bool {
    use core::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    // SAFETY: the handle is checked for null and closed before return.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ended = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        ended
    }
}

/// Process creation flag: the new process gets no console.
#[cfg(windows)]
pub const DETACHED_PROCESS: u32 = 0x0000_0008;

/// True when this process has a console.
#[cfg(windows)]
pub fn has_console() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleCP() -> u32;
    }
    // SAFETY: no arguments and no preconditions. The result is 0 when the process has no console.
    unsafe { GetConsoleCP() != 0 }
}

/// Task Scheduler gives a console program a visible console window. The daemon
/// leaves that console, so the window closes and nobody can end the daemon by accident.
/// With no console, the log lines of the daemon go to `log`.
#[cfg(windows)]
pub fn detach_console(log: &std::path::Path) {
    use core::ffi::c_void;
    use std::os::windows::io::IntoRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeConsole() -> i32;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
    }
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    let file = std::fs::OpenOptions::new().create(true).append(true).open(log);
    // SAFETY: FreeConsole has no preconditions. The file handle is valid, and the
    // process keeps it for all of its life, so it is not closed.
    unsafe {
        FreeConsole();
        if let Ok(file) = file {
            SetStdHandle(STD_ERROR_HANDLE, file.into_raw_handle() as *mut c_void);
        }
    }
}

#[cfg(not(windows))]
pub fn detach_console(_log: &std::path::Path) {}

#[cfg(test)]
mod tests {
    use super::set_frozen;
    use std::process::{Command, Stdio};

    #[test]
    fn freezes_and_resumes_a_child() {
        #[cfg(unix)]
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        #[cfg(windows)]
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let _ = Stdio::null; // used on Windows only
        let pid = child.id();

        assert!(set_frozen(pid, true));
        #[cfg(unix)]
        assert!(state(pid).starts_with('T'), "child is not stopped");
        assert!(set_frozen(pid, false));
        #[cfg(unix)]
        assert!(!state(pid).starts_with('T'), "child did not resume");

        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(unix)]
    fn state(pid: u32) -> String {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let out = Command::new("ps").args(["-o", "state=", "-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}
