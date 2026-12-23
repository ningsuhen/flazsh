use crate::{
    watch, Change, Config, Diff, Environment, Failure, FailureKind, InputMetadata, MAX_STDERR,
    MAX_STDOUT,
};
use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

pub(crate) struct Export {
    pub result: Result<Diff, Failure>,
    pub inputs: Arc<InputMetadata>,
}
struct OwnedGroup {
    child: Child,
    group: libc::pid_t,
    reaped: bool,
}
impl OwnedGroup {
    fn exited(&self) -> Result<bool, Failure> {
        // SAFETY: `siginfo_t` is a plain C struct of integers for which all-zero bytes is a valid value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a live, writable `siginfo_t`; `waitid` with WNOWAIT|WNOHANG only reads child state and fills it, with no other preconditions.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                self.group as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result < 0 {
            return Err(Failure::io(std::io::Error::last_os_error()));
        }
        #[cfg(target_os = "macos")]
        let pid = info.si_pid;
        #[cfg(not(target_os = "macos"))]
        // SAFETY: `info` was filled by a successful `waitid`, so reading the `si_pid` union member is valid.
        let pid = unsafe { info.si_pid() };
        Ok(pid != 0)
    }
    fn finish(&mut self) -> Result<std::process::ExitStatus, Failure> {
        // WNOWAIT keeps the leader PID reserved. Signal only the process group
        // created by this Command, before reaping, avoiding PID reuse hazards.
        // SAFETY: `kill` takes plain integers and has no memory preconditions; `-self.group` targets the process group this struct created, whose leader is not yet reaped.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
        let status = self.child.wait().map_err(Failure::io)?;
        self.reaped = true;
        Ok(status)
    }
}
impl Drop for OwnedGroup {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.finish();
        }
    }
}
fn nonblocking(descriptor: libc::c_int) -> Result<(), Failure> {
    // SAFETY: `fcntl(F_GETFL)` takes only an fd and an integer command; an invalid fd just returns -1, handled below.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    // SAFETY: `fcntl(F_SETFL)` takes plain integers; an invalid fd just returns -1, handled here.
    if flags < 0 || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        Err(Failure::io(std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}
fn drain(
    reader: &mut impl Read,
    bytes: &mut Vec<u8>,
    limit: usize,
    kind: FailureKind,
) -> Result<bool, Failure> {
    loop {
        let mut buffer = [0u8; 8192];
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(length) => {
                if bytes.len() + length > limit {
                    return Err(Failure::new(kind));
                }
                bytes.extend_from_slice(&buffer[..length]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(Failure::io(error)),
        }
    }
}
struct Output {
    stdout: Vec<u8>,
    stderr_bytes: usize,
    status: std::process::ExitStatus,
}
fn command(
    config: &Config,
    cwd: &Path,
    environment: &Environment,
    stopped: &AtomicBool,
) -> Result<Output, Failure> {
    let child = Command::new(&config.executable)
        .args(["export", "json"])
        .env_clear()
        .envs(environment.iter())
        // A cache miss must re-evaluate inherited context, not accept direnv's
        // second-resolution no-op check. Keep DIRENV_DIFF for exact undo/reapply.
        .env_remove("DIRENV_WATCHES")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(Failure::io)?;
    // POSIX process identifiers are positive pid_t values. Install ownership
    // immediately after spawn, before any fallible pipe setup.
    let group = child.id() as libc::pid_t;
    let mut owned = OwnedGroup {
        child,
        group,
        reaped: false,
    };
    let mut stdout = owned
        .child
        .stdout
        .take()
        .ok_or_else(|| Failure::new(FailureKind::Stopped))?;
    let mut stderr = owned
        .child
        .stderr
        .take()
        .ok_or_else(|| Failure::new(FailureKind::Stopped))?;
    nonblocking(stdout.as_raw_fd())?;
    nonblocking(stderr.as_raw_fd())?;
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let mut out_done = false;
    let mut error_done = false;
    let start = Instant::now();
    let mut status = None;
    let result = (|| loop {
        if stopped.load(Ordering::Acquire) {
            return Err(Failure::new(FailureKind::Stopped));
        }
        if start.elapsed() >= config.timeout {
            return Err(Failure::new(FailureKind::Timeout));
        }
        if !out_done {
            out_done = drain(&mut stdout, &mut out, MAX_STDOUT, FailureKind::StdoutLimit)?;
        }
        if !error_done {
            error_done = drain(
                &mut stderr,
                &mut errors,
                MAX_STDERR,
                FailureKind::StderrLimit,
            )?;
        }
        if status.is_none() && owned.exited()? {
            status = Some(owned.finish()?);
        }
        if let (true, true, Some(status)) = (out_done, error_done, status) {
            return Ok(Output {
                stdout: std::mem::take(&mut out),
                stderr_bytes: errors.len(),
                status,
            });
        }
        let mut descriptors = [
            libc::pollfd {
                fd: if out_done { -1 } else { stdout.as_raw_fd() },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if error_done { -1 } else { stderr.as_raw_fd() },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let delay = (config
            .timeout
            .saturating_sub(start.elapsed())
            .min(Duration::from_millis(20))
            .as_millis() as i32)
            .max(1);
        // SAFETY: `descriptors` is a live mutable slice and `len` matches it, so `poll` reads and writes only valid `pollfd` entries.
        let polled = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                delay,
            )
        };
        if polled < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                return Err(Failure::io(error));
            }
        }
    })();
    result.map_err(|mut failure| {
        failure.stdout_bytes = out.len();
        failure.stderr_bytes = errors.len();
        failure
    })
}
struct ExportMap(BTreeMap<String, Option<String>>);
impl<'de> serde::Deserialize<'de> for ExportMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ExportMap;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("unique environment names with string or null values")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<ExportMap, M::Error> {
                let mut values = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, Option<String>>()? {
                    if values.len() >= 4096 || values.insert(name, value).is_some() {
                        return Err(serde::de::Error::custom(
                            "duplicate or excessive environment names",
                        ));
                    }
                }
                Ok(ExportMap(values))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}
fn parse(bytes: &[u8]) -> Result<Diff, Failure> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Diff::default());
    }
    // Null means unset; strings are values, never source text to evaluate.
    let values: ExportMap =
        serde_json::from_slice(bytes).map_err(|_| Failure::new(FailureKind::InvalidJson))?;
    if values.0.len() > 4096 {
        return Err(Failure::new(FailureKind::InvalidDiff));
    }
    let mut changes = Vec::new();
    for (name, value) in values.0 {
        if !crate::valid_name(std::ffi::OsStr::new(&name)) {
            return Err(Failure::new(FailureKind::InvalidDiff));
        }
        match value {
            Some(value) => {
                if value.contains('\0') {
                    return Err(Failure::new(FailureKind::InvalidDiff));
                }
                changes.push(Change::Set {
                    name: name.into(),
                    value: value.into(),
                });
            }
            None => changes.push(Change::Unset { name: name.into() }),
        }
    }
    Ok(Diff { changes })
}
pub(crate) fn export(
    config: &Config,
    cwd: &Path,
    environment: &Environment,
    stopped: &AtomicBool,
) -> Export {
    let before = watch::collect(cwd, environment, &config.executable, None, None);
    let started = SystemTime::now();
    let output = command(config, cwd, environment, stopped);
    let parsed = match &output {
        Ok(output) => parse(&output.stdout),
        Err(failure) => Err(failure.clone()),
    };
    let output_watches = parsed.as_ref().ok().and_then(|diff| {
        diff.changes.iter().find_map(|change| match change {
            Change::Set { name, value } if name == "DIRENV_WATCHES" => Some(value.as_os_str()),
            _ => None,
        })
    });
    let mut inputs = watch::collect(
        cwd,
        environment,
        &config.executable,
        output_watches,
        Some(started),
    );
    let result = match output {
        Ok(output) if !output.status.success() => Err(Failure {
            kind: FailureKind::Exit {
                code: output.status.code(),
            },
            stdout_bytes: output.stdout.len(),
            stderr_bytes: output.stderr_bytes,
        }),
        Ok(output) => {
            if inputs.changed_since(&before) || !inputs.consistent {
                inputs.complete = false;
                Err(Failure {
                    kind: FailureKind::InputsChanged,
                    stdout_bytes: output.stdout.len(),
                    stderr_bytes: output.stderr_bytes,
                })
            } else {
                parsed
            }
        }
        Err(error) => Err(error),
    };
    Export {
        result,
        inputs: Arc::new(inputs),
    }
}
