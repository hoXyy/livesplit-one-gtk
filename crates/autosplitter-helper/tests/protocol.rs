//! Runs the real helper binary and talks to it the way the app does.

use std::{
    io::{BufReader, BufWriter},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use helper_protocol::{Request, Response, VERSION};

struct Helper {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Helper {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_livesplit-autosplitter"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: BufWriter::new(child.stdin.take().unwrap()),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn ask(&mut self, request: Request) -> Response {
        request.write_to(&mut self.input).unwrap();
        Response::read_from(&mut self.output).unwrap()
    }
}

#[test]
fn reads_the_callers_memory() {
    let mut helper = Helper::start();
    let Response::Hello { version, .. } = helper.ask(Request::Hello { version: VERSION }) else {
        panic!("expected a hello");
    };
    assert_eq!(version, VERSION);

    // The helper reads its parent (this test). That takes CAP_SYS_PTRACE or
    // ptrace_scope=0, which a test run usually doesn't have, so accept the
    // kernel's refusal too: the point is that the helper answers correctly.
    let pid = std::process::id();
    assert_eq!(helper.ask(Request::Open { pid }), Response::Ok);

    let value: u64 = 0x0123_4567_89AB_CDEF;
    match helper.ask(Request::Read {
        pid,
        address: &value as *const u64 as u64,
        len: 8,
    }) {
        Response::Data(data) => assert_eq!(data, value.to_ne_bytes()),
        // Without the capability and with ptrace_scope >= 1 the kernel says no.
        Response::Error { errno } => assert_eq!(errno, nix::errno::Errno::EPERM as i32),
        other => panic!("unexpected response {other:?}"),
    }
}

#[test]
fn refuses_root_processes() {
    let mut helper = Helper::start();
    helper.ask(Request::Hello { version: VERSION });
    // PID 1 is usually root's, but in a build sandbox (or when the tests run
    // as root) it may be ours.
    use std::os::unix::fs::MetadataExt;
    let init_owner = std::fs::metadata("/proc/1").map(|m| m.uid()).ok();
    if init_owner == Some(nix::unistd::getuid().as_raw()) {
        return;
    }
    assert_eq!(
        helper.ask(Request::Open { pid: 1 }),
        Response::Error {
            errno: nix::errno::Errno::EPERM as i32
        }
    );
}

#[test]
fn exits_when_the_app_closes_the_pipe() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_livesplit-autosplitter"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}
