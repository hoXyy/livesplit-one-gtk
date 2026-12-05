//! Reads game memory for autosplitters through `livesplit-autosplitter`, a
//! separate helper program (`crates/autosplitter-helper`).
//!
//! Reading another process's memory usually takes `CAP_SYS_PTRACE`. If
//! LiveSplit itself had it, desktop portals (file dialogs and so on) would stop
//! working, because the portal service is not allowed to inspect a process
//! that holds more capabilities than it does. So only the helper gets the
//! capability, and LiveSplit asks it for every read.
//!
//! When no working helper is found, memory is read directly from this process,
//! as before. That still works where `kernel.yama.ptrace_scope` allows it.

use std::{
    env,
    ffi::OsString,
    io::{self, BufReader, BufWriter},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
};

use helper_protocol::{Request, Response, HELPER_NAME, VERSION};
use livesplit_core::auto_splitting::{MemoryReader, NativeMemoryReader, ProcessMemory};

/// Overrides where the helper is looked for. Set it to an empty value to not
/// use a helper at all.
const PATH_VARIABLE: &str = "LIVESPLIT_AUTOSPLITTER_HELPER";

/// How often a helper that stopped is started again before giving up on it.
const MAX_RESTARTS: u32 = 3;

/// Starts the helper the first time an autosplitter attaches to a process.
pub struct HelperMemoryReader {
    shared: Arc<Shared>,
}

impl HelperMemoryReader {
    pub fn new() -> Self {
        Self::with_candidates(helper_candidates())
    }

    fn with_candidates(candidates: Vec<PathBuf>) -> Self {
        Self {
            shared: Arc::new(Shared {
                candidates,
                state: Mutex::new(State {
                    helper: Helper::NotStarted,
                    restarts: 0,
                }),
            }),
        }
    }
}

impl MemoryReader for HelperMemoryReader {
    fn open(&self, pid: u32) -> io::Result<Box<dyn ProcessMemory>> {
        match self.shared.ask(Request::Open { pid }) {
            Some(Ok(Response::Ok)) => Ok(Box::new(HelperProcessMemory {
                pid,
                shared: self.shared.clone(),
            })),
            Some(Ok(response)) => Err(response_error(response)),
            Some(Err(error)) => Err(error),
            None => NativeMemoryReader.open(pid),
        }
    }
}

struct HelperProcessMemory {
    pid: u32,
    shared: Arc<Shared>,
}

impl ProcessMemory for HelperProcessMemory {
    fn read(&self, address: u64, buf: &mut [u8]) -> io::Result<()> {
        let len = u32::try_from(buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "read too large"))?;
        let request = Request::Read {
            pid: self.pid,
            address,
            len,
        };
        match self.shared.ask(request) {
            Some(Ok(Response::Data(data))) if data.len() == buf.len() => {
                buf.copy_from_slice(&data);
                Ok(())
            }
            Some(Ok(response)) => Err(response_error(response)),
            Some(Err(error)) => Err(error),
            // The process was opened through the helper, which has since
            // stopped for good. Reading directly would most likely be refused.
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the autosplitter helper stopped",
            )),
        }
    }
}

fn response_error(response: Response) -> io::Error {
    match response {
        Response::Error { errno } => io::Error::from_raw_os_error(errno),
        other => io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected response from the autosplitter helper: {other:?}"),
        ),
    }
}

struct Shared {
    candidates: Vec<PathBuf>,
    state: Mutex<State>,
}

struct State {
    helper: Helper,
    restarts: u32,
}

enum Helper {
    NotStarted,
    Running(Connection),
    /// No working helper, or it kept stopping. Memory is read directly.
    Unavailable,
}

impl Shared {
    /// Sends a request to the helper, starting it if needed. Returns `None`
    /// when there is no helper to ask.
    fn ask(&self, request: Request) -> Option<io::Result<Response>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if let Helper::NotStarted = state.helper {
            state.helper = match start_first_working(&self.candidates) {
                Some(connection) => Helper::Running(connection),
                None => Helper::Unavailable,
            };
        }
        let Helper::Running(connection) = &mut state.helper else {
            return None;
        };

        match connection.ask(&request) {
            Ok(response) => Some(Ok(response)),
            Err(error) => {
                // The pipe broke, so the helper is gone. Start it again on the
                // next request, unless it keeps happening.
                state.restarts += 1;
                if state.restarts > MAX_RESTARTS {
                    log::error!(
                        "The autosplitter helper stopped too often ({error}); no longer using it"
                    );
                    state.helper = Helper::Unavailable;
                } else {
                    log::warn!("The autosplitter helper stopped ({error}); restarting it");
                    state.helper = Helper::NotStarted;
                }
                Some(Err(error))
            }
        }
    }
}

struct Connection {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Connection {
    fn start(path: &Path) -> io::Result<(Self, bool)> {
        let mut child = Command::new(path)
            // The helper needs nothing from the environment, and it may run
            // with elevated privileges, so it gets none of it.
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut connection = Self {
            input: BufWriter::new(child.stdin.take().expect("stdin is piped")),
            output: BufReader::new(child.stdout.take().expect("stdout is piped")),
            child,
        };
        match connection.ask(&Request::Hello { version: VERSION })? {
            Response::Hello {
                version: VERSION,
                privileged,
            } => Ok((connection, privileged)),
            Response::Hello { version, .. } => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("it speaks protocol version {version}, LiveSplit needs {VERSION}"),
            )),
            other => Err(response_error(other)),
        }
    }

    fn ask(&mut self, request: &Request) -> io::Result<Response> {
        request.write_to(&mut self.input)?;
        Response::read_from(&mut self.output)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // The helper keeps no state, so stopping it at any point is fine.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_first_working(candidates: &[PathBuf]) -> Option<Connection> {
    for path in candidates {
        match Connection::start(path) {
            Ok((connection, privileged)) => {
                if privileged {
                    log::info!("Autosplitters read game memory through {}", path.display());
                } else {
                    log::info!(
                        "Autosplitters read game memory through {}, which doesn't have \
                         CAP_SYS_PTRACE; reading depends on kernel.yama.ptrace_scope",
                        path.display()
                    );
                }
                return Some(connection);
            }
            Err(error) => {
                log::warn!(
                    "Couldn't use the autosplitter helper {}: {error}",
                    path.display()
                );
            }
        }
    }
    log::info!(
        "No autosplitter helper found; autosplitters read game memory directly, which \
         depends on kernel.yama.ptrace_scope"
    );
    None
}

/// Where to look for the helper, in order. The first one that starts and
/// speaks the right protocol version is used.
fn helper_candidates() -> Vec<PathBuf> {
    let override_path = env::var_os(PATH_VARIABLE);
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    candidates(override_path, option_env!("LIVESPLIT_HELPER_PATH"), exe_dir)
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

fn candidates(
    override_path: Option<OsString>,
    build_time_path: Option<&str>,
    exe_dir: Option<PathBuf>,
) -> Vec<PathBuf> {
    if let Some(path) = override_path {
        return if path.is_empty() {
            Vec::new()
        } else {
            vec![path.into()]
        };
    }

    let mut paths = Vec::new();
    // NixOS security wrapper, which carries the capability.
    paths.push(Path::new("/run/wrappers/bin").join(HELPER_NAME));
    // Set by packages that install the helper somewhere else.
    if let Some(path) = build_time_path.filter(|path| !path.is_empty()) {
        paths.push(path.into());
    }
    if let Some(dir) = exe_dir {
        // `cargo build`, and installs that keep both programs together.
        paths.push(dir.join(HELPER_NAME));
        // `/usr/bin` + `/usr/lib/livesplit-one-gtk`, and the same in a Nix
        // store path.
        if let Some(prefix) = dir.parent() {
            paths.push(prefix.join("lib/livesplit-one-gtk").join(HELPER_NAME));
            paths.push(prefix.join("libexec/livesplit-one-gtk").join(HELPER_NAME));
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_replaces_all_other_paths() {
        let paths = candidates(
            Some("/custom/helper".into()),
            Some("/build/helper"),
            Some("/usr/bin".into()),
        );
        assert_eq!(paths, [PathBuf::from("/custom/helper")]);
    }

    #[test]
    fn empty_override_disables_the_helper() {
        let paths = candidates(Some("".into()), Some("/build/helper"), None);
        assert!(paths.is_empty());
    }

    #[test]
    fn default_search_order() {
        let paths = candidates(None, Some("/build/helper"), Some("/usr/bin".into()));
        assert_eq!(
            paths,
            [
                "/run/wrappers/bin/livesplit-autosplitter",
                "/build/helper",
                "/usr/bin/livesplit-autosplitter",
                "/usr/lib/livesplit-one-gtk/livesplit-autosplitter",
                "/usr/libexec/livesplit-one-gtk/livesplit-autosplitter",
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn without_a_helper_memory_is_read_directly() {
        let reader = HelperMemoryReader::with_candidates(Vec::new());
        let value: u64 = 0x0123_4567_89AB_CDEF;
        let memory = reader.open(std::process::id()).unwrap();
        let mut buf = [0; 8];
        memory.read(&value as *const u64 as u64, &mut buf).unwrap();
        assert_eq!(u64::from_ne_bytes(buf), value);
    }

    #[test]
    fn a_broken_candidate_is_skipped() {
        let reader = HelperMemoryReader::with_candidates(vec!["/nonexistent/helper".into()]);
        // Falls back to reading directly, which works on our own process.
        assert!(reader.open(std::process::id()).is_ok());
    }

    /// Uses the real helper when it has been built (`cargo build` builds it
    /// next to the test binary's parent directory).
    #[test]
    fn talks_to_the_real_helper() {
        let Some(helper) = env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.join(HELPER_NAME)))
            .filter(|path| path.is_file())
        else {
            eprintln!("helper not built, skipping");
            return;
        };
        let reader = HelperMemoryReader::with_candidates(vec![helper]);
        let memory = reader.open(std::process::id()).unwrap();
        let value: u64 = 0x0123_4567_89AB_CDEF;
        let mut buf = [0; 8];
        // The helper is our child, so reading us takes CAP_SYS_PTRACE or
        // ptrace_scope=0. Either the read works or the kernel refuses it.
        match memory.read(&value as *const u64 as u64, &mut buf) {
            Ok(()) => assert_eq!(u64::from_ne_bytes(buf), value),
            Err(error) => assert_eq!(error.raw_os_error(), Some(1), "{error}"),
        }
        // A process that isn't ours is refused by the helper itself. PID 1 is
        // usually root's, but in a build sandbox it may be ours.
        use std::os::unix::fs::MetadataExt;
        let init_owner = std::fs::metadata("/proc/1").map(|m| m.uid()).ok();
        if init_owner != Some(nix::unistd::getuid().as_raw()) {
            assert!(reader.open(1).is_err());
        }
    }
}
