//! `livesplit-autosplitter`: reads game memory for LiveSplit One.
//!
//! Autosplitters need to read the memory of the game they watch, which on most
//! systems takes `CAP_SYS_PTRACE`. Giving that capability to LiveSplit One
//! itself breaks its desktop portals (file dialogs and so on), because the
//! portal service is then no longer allowed to inspect the app. So the app
//! starts this helper instead, and only the helper gets the capability.
//!
//! The helper talks to the app over stdin and stdout, using the messages in
//! `helper-protocol`, and does nothing else. It only reads processes that
//! belong to the user who started it: `CAP_SYS_PTRACE` would otherwise let it
//! read any process on the system, including other users' and root's.

use std::{
    fs,
    io::{self, BufReader, BufWriter, Write},
    os::unix::fs::MetadataExt,
    process::ExitCode,
};

use helper_protocol::{Request, Response, MAX_READ_LEN, VERSION};
use nix::{
    errno::Errno,
    sys::uio::{process_vm_readv, RemoteIoVec},
    unistd::{getuid, Pid, Uid},
};

fn main() -> ExitCode {
    // Nothing here ever runs another program, and this makes sure nothing
    // could gain privileges through one.
    let _ = nix::sys::prctl::set_no_new_privs();

    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    let mut helper = Helper {
        uid: getuid(),
        greeted: false,
    };

    loop {
        let request = match Request::read_from(&mut input) {
            // The app closed the pipe, usually because it exited.
            Ok(None) => return ExitCode::SUCCESS,
            Ok(Some(request)) => request,
            Err(error) => {
                eprintln!("livesplit-autosplitter: invalid request: {error}");
                return ExitCode::FAILURE;
            }
        };
        let response = helper.handle(request);
        if response
            .write_to(&mut output)
            .and_then(|_| output.flush())
            .is_err()
        {
            return ExitCode::FAILURE;
        }
    }
}

struct Helper {
    /// The user who started the helper. Only their processes are read.
    uid: Uid,
    greeted: bool,
}

impl Helper {
    fn handle(&mut self, request: Request) -> Response {
        match request {
            Request::Hello { .. } => {
                self.greeted = true;
                Response::Hello {
                    version: VERSION,
                    privileged: has_cap_sys_ptrace(),
                }
            }
            // The app must check the version before anything else.
            _ if !self.greeted => Response::Error {
                errno: Errno::EPROTO as i32,
            },
            Request::Open { pid } => match self.check_owner(pid) {
                Ok(()) => Response::Ok,
                Err(error) => Response::from_error(&error),
            },
            Request::Read { pid, address, len } => match self.read(pid, address, len) {
                Ok(data) => Response::Data(data),
                Err(error) => Response::from_error(&error),
            },
        }
    }

    /// Refuses processes that aren't the caller's own. `/proc/<pid>` belongs to
    /// the process's user, or to root if the process is protected from being
    /// inspected (setuid programs, for example), which this refuses too.
    ///
    /// This runs before every read, so a process id that is reused by another
    /// user's process is refused from then on.
    fn check_owner(&self, pid: u32) -> io::Result<()> {
        let pid = i32::try_from(pid).map_err(|_| Errno::ESRCH)?;
        if pid <= 0 {
            return Err(Errno::ESRCH.into());
        }
        let metadata = fs::metadata(format!("/proc/{pid}")).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Errno::ESRCH.into()
            } else {
                error
            }
        })?;
        if metadata.uid() != self.uid.as_raw() {
            return Err(Errno::EPERM.into());
        }
        Ok(())
    }

    fn read(&self, pid: u32, address: u64, len: u32) -> io::Result<Vec<u8>> {
        if len > MAX_READ_LEN {
            return Err(Errno::EINVAL.into());
        }
        self.check_owner(pid)?;

        let mut data = vec![0; len as usize];
        if len == 0 {
            return Ok(data);
        }
        let remote = RemoteIoVec {
            base: usize::try_from(address).map_err(|_| Errno::EFAULT)?,
            len: len as usize,
        };
        let read = process_vm_readv(
            Pid::from_raw(pid as i32),
            &mut [io::IoSliceMut::new(&mut data)],
            &[remote],
        )?;
        // Part of the range wasn't mapped. Autosplitters expect all or nothing.
        if read != data.len() {
            return Err(Errno::EFAULT.into());
        }
        Ok(data)
    }
}

/// Whether the helper may read memory beyond what `ptrace_scope` allows. Only
/// reported to the app, which logs it.
fn has_cap_sys_ptrace() -> bool {
    const CAP_SYS_PTRACE: u32 = 19;
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|caps| u64::from_str_radix(caps.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << CAP_SYS_PTRACE) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn greeted_helper() -> Helper {
        Helper {
            uid: getuid(),
            greeted: true,
        }
    }

    #[test]
    fn requests_before_hello_are_refused() {
        let mut helper = Helper {
            uid: getuid(),
            greeted: false,
        };
        let pid = std::process::id();
        assert_eq!(
            helper.handle(Request::Open { pid }),
            Response::Error {
                errno: Errno::EPROTO as i32
            }
        );
    }

    #[test]
    fn own_process_is_allowed() {
        assert!(greeted_helper().check_owner(std::process::id()).is_ok());
    }

    #[test]
    fn other_users_processes_are_refused() {
        // A uid nobody uses, so even our own process counts as someone else's.
        let helper = Helper {
            uid: Uid::from_raw(u32::MAX - 1),
            greeted: true,
        };
        let error = helper.check_owner(std::process::id()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EPERM as i32));
    }

    #[test]
    fn missing_and_invalid_processes_are_refused() {
        let helper = greeted_helper();
        for pid in [0, u32::MAX, i32::MAX as u32] {
            let error = helper.check_owner(pid).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(Errno::ESRCH as i32), "{pid}");
        }
    }

    #[test]
    fn reads_own_memory() {
        let value: u64 = 0x0123_4567_89AB_CDEF;
        let data = greeted_helper()
            .read(std::process::id(), &value as *const u64 as u64, 8)
            .unwrap();
        assert_eq!(data, value.to_ne_bytes());
    }

    #[test]
    fn unmapped_memory_is_an_error() {
        assert!(greeted_helper().read(std::process::id(), 0, 8).is_err());
    }

    #[test]
    fn oversized_reads_are_refused() {
        let error = greeted_helper()
            .read(std::process::id(), 0, MAX_READ_LEN + 1)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::EINVAL as i32));
    }
}
