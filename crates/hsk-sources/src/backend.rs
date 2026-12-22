//! Bounded real backends and deterministic recording fakes.
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};
use thiserror::Error;

/// Explicit credential environment; values are never serialized or Debug-printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Environment(pub BTreeMap<String, String>);
impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Environment { values: [redacted] }")
    }
}
impl Environment {
    /// Capture once at the application boundary, before starting background work.
    pub fn capture() -> Self {
        Self(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
        )
    }
    /// Resolve a named credential from the captured environment.
    pub fn get(&self, name: &str) -> Result<String, SourceError> {
        self.0.get(name).cloned().ok_or(SourceError::Credential)
    }
}

/// Maximum combined command output and maximum HTTP response bytes.
pub const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

/// Sanitized source failures; external output and credentials are never included.
#[derive(Debug, Error)]
pub enum SourceError {
    /// Filesystem or process I/O failure.
    #[error("source I/O failure: {0}")]
    Io(#[from] io::Error),
    /// A backend exceeded its deadline.
    #[error("source timed out")]
    Timeout,
    /// An external command exited unsuccessfully.
    #[error("command exited with status {0}")]
    CommandFailed(i32),
    /// A recognized payload could not be decoded.
    #[error("invalid {0}")]
    Decode(&'static str),
    /// An HTTP operation failed (details deliberately discarded).
    #[error("HTTP request failed")]
    Http,
    /// Server response status.
    #[error("HTTP status {0}")]
    HttpStatus(u16),
    /// A configured credential was not available or invalid.
    #[error("bearer credential unavailable or invalid")]
    Credential,
    /// The HTTP body exceeded the byte limit.
    #[error("source response exceeds byte limit")]
    TooLarge,
    /// No fake response was supplied or its mutex was poisoned.
    #[error("fake backend response unavailable")]
    FakeUnavailable,
}

/// Captured command output, bounded by the backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code; -1 denotes signal termination.
    pub status: i32,
    /// Captured stdout bytes.
    pub stdout: Vec<u8>,
    /// Captured stderr bytes.
    pub stderr: Vec<u8>,
}
/// All external command execution passes through this interface.
pub trait CommandRunner: Send + Sync {
    /// Run the program and argument vector within the deadline.
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SourceError>;
}
/// HTTP transport resolves a bearer credential by environment name at request time.
pub trait HttpGet: Send + Sync {
    /// Fetch bytes using an optional bearer environment variable and a deadline.
    fn get(
        &self,
        url: &str,
        bearer_env: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<u8>, SourceError>;
}

/// std process runner using a dedicated Unix process group and nonblocking pipes.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealCommandRunner;
struct ChildGuard {
    child: Child,
    reaped: bool,
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            // The unreaped group leader reserves the PID until after the signal.
            if let Ok(pid) = i32::try_from(self.child.id()) {
                let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
fn nonblocking(pipe: &impl std::os::fd::AsFd) -> Result<(), SourceError> {
    let flags = fcntl(pipe, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    fcntl(
        pipe,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(io::Error::from)?;
    Ok(())
}
// Bounded work per polling tick keeps floods from defeating the deadline.
fn drain(
    pipe: &mut impl Read,
    bytes: &mut Vec<u8>,
    remaining: &mut usize,
) -> Result<bool, SourceError> {
    let mut buffer = [0u8; 8192];
    for _ in 0..32 {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                let keep = n.min(*remaining);
                bytes.extend_from_slice(&buffer[..keep]);
                *remaining -= keep;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}
impl CommandRunner for RealCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SourceError> {
        let start = Instant::now();
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let mut guard = ChildGuard {
            child,
            reaped: false,
        };
        let mut stdout = guard
            .child
            .stdout
            .take()
            .ok_or(SourceError::Decode("stdout pipe"))?;
        let mut stderr = guard
            .child
            .stderr
            .take()
            .ok_or(SourceError::Decode("stderr pipe"))?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        let mut output = CommandOutput::default();
        let mut remaining = OUTPUT_LIMIT;
        loop {
            if start.elapsed() >= timeout {
                return Err(SourceError::Timeout);
            }
            let out_done = drain(&mut stdout, &mut output.stdout, &mut remaining)?;
            let err_done = drain(&mut stderr, &mut output.stderr, &mut remaining)?;
            if let Some(status) = guard.child.try_wait()? {
                guard.reaped = true;
                output.status = status.code().unwrap_or(-1);
                // Once reaped, never signal a possibly reused process-group ID.
                // Drain buffered bytes, but do not wait for descendants holding pipes.
                if !out_done {
                    let _ = drain(&mut stdout, &mut output.stdout, &mut remaining)?;
                }
                if !err_done {
                    let _ = drain(&mut stderr, &mut output.stderr, &mut remaining)?;
                }
                return Ok(output);
            }
            std::thread::sleep(
                Duration::from_millis(2).min(timeout.saturating_sub(start.elapsed())),
            );
        }
    }
}

/// Blocking rustls HTTP client with an explicit credential environment.
#[derive(Debug, Default, Clone)]
pub struct RealHttpGet {
    /// Captured credentials, never included in diagnostics.
    pub environment: Environment,
}
impl HttpGet for RealHttpGet {
    fn get(
        &self,
        url: &str,
        bearer_env: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<u8>, SourceError> {
        let key = bearer_env
            .map(|name| self.environment.get(name))
            .transpose()?;
        http_request(url, key.as_deref(), timeout)
    }
}

fn http_request(url: &str, key: Option<&str>, timeout: Duration) -> Result<Vec<u8>, SourceError> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| SourceError::Http)?;
    let mut request = client.get(url);
    if let Some(key) = key {
        let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| SourceError::Credential)?;
        header.set_sensitive(true);
        request = request.header(reqwest::header::AUTHORIZATION, header);
    }
    let response = request.send().map_err(|e| {
        if e.is_timeout() {
            SourceError::Timeout
        } else {
            SourceError::Http
        }
    })?;
    if !response.status().is_success() {
        return Err(SourceError::HttpStatus(response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    response
        .take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| SourceError::Http)?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err(SourceError::TooLarge);
    }
    Ok(bytes)
}

/// Recorded command invocation (no shell expansion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCall {
    /// Executable.
    pub program: String,
    /// Argument vector.
    pub args: Vec<String>,
    /// Requested deadline.
    pub timeout: Duration,
}
/// Queue-backed command fake; calls are recorded even for failures.
#[derive(Default)]
pub struct FakeCommandRunner {
    responses: Mutex<VecDeque<Result<CommandOutput, SourceError>>>,
    calls: Mutex<Vec<CommandCall>>,
}
impl std::fmt::Debug for FakeCommandRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeCommandRunner { responses: [redacted] }")
    }
}
impl FakeCommandRunner {
    /// Construct with responses consumed in order.
    pub fn new(responses: impl IntoIterator<Item = Result<CommandOutput, SourceError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            calls: Mutex::new(vec![]),
        }
    }
    /// Return a copy of all invocations.
    pub fn calls(&self) -> Vec<CommandCall> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}
impl CommandRunner for FakeCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SourceError> {
        self.calls
            .lock()
            .map_err(|_| SourceError::FakeUnavailable)?
            .push(CommandCall {
                program: program.into(),
                args: args.iter().map(|s| (*s).into()).collect(),
                timeout,
            });
        self.responses
            .lock()
            .map_err(|_| SourceError::FakeUnavailable)?
            .pop_front()
            .ok_or(SourceError::FakeUnavailable)?
    }
}
/// Recorded HTTP request; contains only the name of the credential variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpCall {
    /// Requested URL.
    pub url: String,
    /// Name of the credential variable.
    pub bearer_env: Option<String>,
    /// Requested deadline.
    pub timeout: Duration,
}
/// Queue-backed HTTP fake that never reads the environment.
#[derive(Default)]
pub struct FakeHttpGet {
    responses: Mutex<VecDeque<Result<Vec<u8>, SourceError>>>,
    calls: Mutex<Vec<HttpCall>>,
}
impl std::fmt::Debug for FakeHttpGet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeHttpGet { responses: [redacted] }")
    }
}
impl FakeHttpGet {
    /// Construct with responses consumed in order.
    pub fn new(responses: impl IntoIterator<Item = Result<Vec<u8>, SourceError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            calls: Mutex::new(vec![]),
        }
    }
    /// Return a copy of all requests.
    pub fn calls(&self) -> Vec<HttpCall> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}
impl HttpGet for FakeHttpGet {
    fn get(
        &self,
        url: &str,
        bearer_env: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<u8>, SourceError> {
        self.calls
            .lock()
            .map_err(|_| SourceError::FakeUnavailable)?
            .push(HttpCall {
                url: url.into(),
                bearer_env: bearer_env.map(str::to_owned),
                timeout,
            });
        self.responses
            .lock()
            .map_err(|_| SourceError::FakeUnavailable)?
            .pop_front()
            .ok_or(SourceError::FakeUnavailable)?
    }
}

pub(crate) fn checked_run(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    seconds: u64,
) -> Result<Vec<u8>, SourceError> {
    let output = runner.run(program, args, Duration::from_secs(seconds))?;
    if output.status != 0 {
        return Err(SourceError::CommandFailed(output.status));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    // Loopback HTTP fixtures exercise the real transport without reading an environment key.
    fn server(
        status: &str,
        body: Vec<u8>,
        expected_key: Option<&str>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        let status = status.to_owned();
        let expected_key = expected_key.map(str::to_owned);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                headers.push_str(&line);
            }
            if let Some(key) = expected_key {
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {key}"))
                );
            }
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            // Error statuses and oversized bodies can make the client close early.
            let _ = stream.write_all(&body);
        });
        (url, handle)
    }

    #[test]
    fn real_http_success_and_bearer_error_never_print_key() {
        let (url, thread) = server("200 OK", b"{\"data\":[]}".to_vec(), None);
        assert_eq!(
            RealHttpGet::default()
                .get(&url, None, Duration::from_secs(5))
                .unwrap(),
            b"{\"data\":[]}"
        );
        thread.join().unwrap();
        let key = "synthetic-not-a-real-key";
        let (url, thread) = server("401 Unauthorized", key.as_bytes().to_vec(), Some(key));
        let error = http_request(&url, Some(key), Duration::from_secs(5)).unwrap_err();
        thread.join().unwrap();
        assert!(matches!(error, SourceError::HttpStatus(401)));
        assert!(!format!("{error} {error:?} {:?}", RealHttpGet::default()).contains(key));
        let invalid = "synthetic-key\r\nInvalid: header";
        let error =
            http_request("http://127.0.0.1:0", Some(invalid), Duration::from_secs(1)).unwrap_err();
        assert!(matches!(error, SourceError::Credential));
        assert!(!format!("{error:?}").contains(invalid));
    }

    #[test]
    fn explicit_environment_resolves_bearer_without_process_mutation() {
        let key = "synthetic-injected-key";
        let name = "HSK_SYNTHETIC_HTTP_KEY";
        let original = std::env::var_os(name);
        let (url, thread) = server("200 OK", b"{}".to_vec(), Some(key));
        let http = RealHttpGet {
            environment: Environment([(name.into(), key.into())].into()),
        };
        assert_eq!(
            http.get(&url, Some(name), Duration::from_secs(5)).unwrap(),
            b"{}"
        );
        thread.join().unwrap();
        assert_eq!(std::env::var_os(name), original);
        assert!(!format!("{http:?}").contains(key));
    }

    #[test]
    fn real_http_caps_body_and_does_not_follow_redirects() {
        let (url, thread) = server("200 OK", vec![b'x'; OUTPUT_LIMIT + 1], None);
        assert!(matches!(
            RealHttpGet::default().get(&url, None, Duration::from_secs(5)),
            Err(SourceError::TooLarge)
        ));
        thread.join().unwrap();
        let (url, thread) = server("302 Found", vec![], None);
        assert!(matches!(
            RealHttpGet::default().get(&url, None, Duration::from_secs(5)),
            Err(SourceError::HttpStatus(302))
        ));
        thread.join().unwrap();
    }

    #[test]
    fn command_pipe_drain_bounds_work_and_combined_output() {
        let mut first = io::Cursor::new(vec![b'a'; 300_000]);
        let mut second = io::Cursor::new(vec![b'b'; 300_000]);
        let mut out = vec![];
        let mut err = vec![];
        let mut remaining = 100;
        assert!(!drain(&mut first, &mut out, &mut remaining).unwrap());
        assert_eq!(first.position(), 262_144);
        assert!(!drain(&mut second, &mut err, &mut remaining).unwrap());
        assert_eq!(out.len() + err.len(), 100);
        assert!(drain(&mut first, &mut out, &mut remaining).unwrap());
    }
}
