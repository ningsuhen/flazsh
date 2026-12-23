//! Bounded, byte-exact environment wire transactions. No shell text is evaluated.
//!
//! Standard prefix F0..3 is preserved. BEGIN: cwd, epoch, encoded byte count.
//! PART: offset, bytes. RESOLVE: output offset. The input stream is alternating
//! netstrings (name,value). Output records are netstrings (set,name,value) or
//! (unset,name). A client buffers all bytes and rechecks generation/cwd/epoch
//! before applying any record. PENDING becomes an unsolicited ready/failed
//! status; output is fetched only on demand, never by an idle polling timer.
use crate::{
    framing::{encode, Frame},
    state::DaemonState,
};
use flazsh_env::{Change, Config, Environment, Request, Service};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const MAX_BYTES: usize = 256 * 1024;
const CHUNK: usize = 6 * 1024;
// Leave room for a 4096-byte cwd plus the prefix and metadata in an 8 KiB frame.
const OUTPUT_CHUNK: usize = 3 * 1024;
const MAX_TRANSACTIONS: usize = 16;
const TTL: Duration = Duration::from_secs(30);

struct Permit(Arc<AtomicUsize>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
struct Transaction {
    frame: Frame,
    cwd: Vec<u8>,
    epoch: u64,
    revision: u64,
    expected: usize,
    started: Instant,
    phase: Phase,
    permit: Arc<Permit>,
}
enum Phase {
    Building(Vec<u8>),
    Pending,
    Ready(Vec<u8>),
    Failed,
}
struct Inner {
    service: Option<Service>,
    transactions: HashMap<u64, Transaction>,
}
pub struct Lane {
    inner: Mutex<Inner>,
    active: Arc<AtomicUsize>,
    updates: broadcast::Sender<u64>,
}
impl Default for Lane {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                service: None,
                transactions: HashMap::new(),
            }),
            active: Arc::new(AtomicUsize::new(0)),
            updates: broadcast::channel(64).0,
        }
    }
}
impl Lane {
    pub fn enable(&self, config: Config) -> Result<(), flazsh_env::Error> {
        // Startup only: executable must be explicit and absolute; no PATH search.
        let service = Service::start(config)?;
        self.inner.lock().service = Some(service);
        Ok(())
    }
    /// Cached direnv exports, for the `env_cache_entries` gauge.
    pub fn cache_entries(&self) -> usize {
        self.inner
            .lock()
            .service
            .as_ref()
            .map_or(0, Service::cache_entries)
    }
    pub fn enabled(&self) -> bool {
        self.inner.lock().service.is_some()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.updates.subscribe()
    }
    pub fn discard(&self, session: u64) {
        self.inner.lock().transactions.remove(&session);
    }
    /// Small completion push only. The transaction remains bounded until fetched,
    /// replaced, expired on admission, or disconnected.
    pub fn ready(&self, session: u64, state: &DaemonState) -> Option<Vec<u8>> {
        let inner = self.inner.lock();
        let entry = inner.transactions.get(&session)?;
        if entry.started.elapsed() > TTL
            || state.environment_revision(session) != Some(entry.revision)
        {
            return None;
        }
        match entry.phase {
            Phase::Ready(_) => Some(status(&entry.frame, b"ready")),
            Phase::Failed => Some(status(&entry.frame, b"failed")),
            _ => None,
        }
    }
}
pub fn handles(operation: &str) -> bool {
    matches!(operation, "ENV_BEGIN" | "ENV_PART" | "ENV_RESOLVE")
}
fn number<T: std::str::FromStr>(frame: &Frame, index: usize) -> Option<T> {
    frame.field_str(index)?.parse().ok()
}
fn reply(frame: &Frame, operation: &str, extra: &[&[u8]]) -> Vec<u8> {
    let fields: Vec<_> = frame
        .fields
        .iter()
        .take(4)
        .map(Vec::as_slice)
        .chain(extra.iter().copied())
        .collect();
    let mut out = Vec::new();
    encode(&mut out, frame.reqid, operation, &fields);
    out
}
fn status(frame: &Frame, value: &[u8]) -> Vec<u8> {
    reply(frame, "ENV_STATUS", &[value])
}
fn matches(entry: &Transaction, frame: &Frame, revision: Option<u64>) -> bool {
    revision == Some(entry.revision)
        && frame.fields.first() == entry.frame.fields.first()
        && frame.fields.get(2..4) == entry.frame.fields.get(2..4)
        && frame.reqid >= entry.frame.reqid
}
pub fn dispatch(frame: &Frame, session: u64, state: &DaemonState) -> Vec<u8> {
    if !crate::protocol::valid_prefix(frame)
        || !(1..4).all(|index| {
            frame.fields[index].len() <= 20 && frame.fields[index].iter().all(u8::is_ascii_digit)
        })
        || !state.matches_token(session, frame.field_str(0).unwrap_or(""))
    {
        // An invalid/unbounded prefix cannot safely be echoed back.
        let mut out = Vec::new();
        encode(
            &mut out,
            frame.reqid,
            "ERROR",
            &[b"invalid environment prefix"],
        );
        return out;
    }
    // Defense in depth for direct callers as well as the bounded frame parser.
    if frame.fields.len() > 64 || frame.fields.iter().map(|f| f.len() + 8).sum::<usize>() > 8192 {
        state.environment.discard(session);
        return status(frame, b"oversized");
    }
    let lane = &state.environment;
    let mut inner = lane.inner.lock();
    inner
        .transactions
        .retain(|_, entry| entry.started.elapsed() <= TTL);
    let Some(service) = inner.service.clone() else {
        return status(frame, b"disabled");
    };
    if frame.op == "ENV_BEGIN" {
        let (Some(cwd), Some(epoch), Some(expected)) = (
            frame.fields.get(4),
            number::<u64>(frame, 5),
            number::<usize>(frame, 6),
        ) else {
            return status(frame, b"invalid");
        };
        if frame.fields.len() != 7
            || expected > MAX_BYTES
            || cwd.len() > 4096
            || !PathBuf::from(OsString::from_vec(cwd.clone())).is_absolute()
            || cwd.contains(&0)
        {
            return status(frame, b"invalid");
        }
        let Some(revision) =
            state.claim_environment(session, frame.reqid, cwd, number(frame, 3).unwrap(), epoch)
        else {
            return status(frame, b"stale");
        };
        inner.transactions.remove(&session);
        if lane
            .active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_TRANSACTIONS).then_some(n + 1)
            })
            .is_err()
        {
            return status(frame, b"busy");
        }
        inner.transactions.insert(
            session,
            Transaction {
                frame: frame.clone(),
                cwd: cwd.clone(),
                epoch,
                revision,
                expected,
                started: Instant::now(),
                phase: Phase::Building(Vec::with_capacity(expected)),
                permit: Arc::new(Permit(Arc::clone(&lane.active))),
            },
        );
        return status(frame, b"building");
    }
    let Some(entry) = inner.transactions.get_mut(&session) else {
        return status(frame, b"missing");
    };
    if !matches(entry, frame, state.environment_revision(session)) {
        // A delayed old message cannot delete a newer transaction.
        return status(frame, b"stale");
    }
    match frame.op.as_str() {
        "ENV_PART" => {
            let (Some(offset), Some(bytes)) = (number::<usize>(frame, 4), frame.fields.get(5))
            else {
                inner.transactions.remove(&session);
                return status(frame, b"invalid");
            };
            let Phase::Building(buffer) = &mut entry.phase else {
                return status(frame, b"invalid");
            };
            if frame.fields.len() != 6
                || bytes.len() > CHUNK
                || offset != buffer.len()
                || bytes.len() > entry.expected - buffer.len()
            {
                inner.transactions.remove(&session);
                return status(frame, b"invalid");
            }
            buffer.extend_from_slice(bytes);
            status(frame, b"building")
        }
        "ENV_RESOLVE" => {
            let Some(offset) = number::<usize>(frame, 4) else {
                return status(frame, b"invalid");
            };
            if frame.fields.len() != 5 {
                return status(frame, b"invalid");
            }
            match &entry.phase {
                Phase::Ready(bytes) => {
                    if offset > bytes.len() {
                        return status(frame, b"invalid");
                    }
                    let end = (offset + OUTPUT_CHUNK).min(bytes.len());
                    let complete = end == bytes.len();
                    let response = reply(
                        frame,
                        "ENV_DIFF",
                        &[
                            b"fresh",
                            &entry.cwd,
                            entry.epoch.to_string().as_bytes(),
                            bytes.len().to_string().as_bytes(),
                            offset.to_string().as_bytes(),
                            &bytes[offset..end],
                        ],
                    );
                    if complete {
                        inner.transactions.remove(&session);
                    }
                    response
                }
                Phase::Failed => {
                    inner.transactions.remove(&session);
                    status(frame, b"failed")
                }
                Phase::Pending => status(frame, b"pending"),
                Phase::Building(buffer) => {
                    if offset != 0 || buffer.len() != entry.expected {
                        return status(frame, b"incomplete");
                    }
                    let environment = match decode_environment(buffer) {
                        Some(environment) => environment,
                        None => {
                            inner.transactions.remove(&session);
                            return status(frame, b"invalid");
                        }
                    };
                    let request = Request {
                        cwd: PathBuf::from(OsString::from_vec(entry.cwd.clone())),
                        environment,
                        generation: number(frame, 3).unwrap(),
                        invalidation_generation: entry.epoch,
                    };
                    let receiver = match service.try_request(request.clone()) {
                        Ok(receiver) => receiver,
                        Err(_) => {
                            inner.transactions.remove(&session);
                            return status(frame, b"busy");
                        }
                    };
                    entry.phase = Phase::Pending;
                    entry.frame = frame.clone();
                    let permit = Arc::clone(&entry.permit);
                    let revision = entry.revision;
                    let prefix = frame.fields[..4].to_vec();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let response = receiver.await;
                        let bytes = response.ok().and_then(Result::ok).and_then(|resolution| {
                            resolution
                                .fresh_for(&request)
                                .and_then(|snapshot| encode_diff(&snapshot.diff.changes))
                        });
                        let mut inner = state.environment.inner.lock();
                        if let Some(current) = inner.transactions.get_mut(&session) {
                            if Arc::ptr_eq(&current.permit, &permit)
                                && current.revision == revision
                                && current.frame.fields[..4] == prefix
                                && current.started.elapsed() <= TTL
                                && state.environment_revision(session) == Some(revision)
                            {
                                current.phase = bytes.map_or(Phase::Failed, Phase::Ready);
                                let _ = state.environment.updates.send(session);
                            }
                        }
                    });
                    status(frame, b"pending")
                }
            }
        }
        _ => status(frame, b"invalid"),
    }
}
fn take_netstring<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let colon = input.iter().position(|b| *b == b':')?;
    if colon == 0 || colon > 6 || !input[..colon].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let length: usize = std::str::from_utf8(&input[..colon]).ok()?.parse().ok()?;
    let rest = &input[colon + 1..];
    if length >= rest.len() || rest[length] != b',' {
        return None;
    }
    let value = &rest[..length];
    *input = &rest[length + 1..];
    Some(value)
}
fn decode_environment(mut bytes: &[u8]) -> Option<Environment> {
    let mut values = Vec::new();
    while !bytes.is_empty() {
        if values.len() == 4096 {
            return None;
        }
        let name = OsString::from_vec(take_netstring(&mut bytes)?.to_vec());
        let value = OsString::from_vec(take_netstring(&mut bytes)?.to_vec());
        values.push((name, value));
    }
    Environment::new(values).ok()
}
fn netstring(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    let length = bytes.len().to_string();
    if out.len().checked_add(length.len() + bytes.len() + 2)? > MAX_BYTES {
        return None;
    }
    out.extend_from_slice(length.as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
    out.push(b',');
    Some(())
}
fn encode_diff(changes: &[Change]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for change in changes {
        match change {
            Change::Set { name, value } => {
                netstring(&mut out, b"set")?;
                netstring(&mut out, name.as_bytes())?;
                netstring(&mut out, value.as_bytes())?;
            }
            Change::Unset { name } => {
                netstring(&mut out, b"unset")?;
                netstring(&mut out, name.as_bytes())?;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::DirBuilderExt, sync::atomic::AtomicU64};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    // The production provider deadline (flazsh_env::Config::default). The deadline
    // runs from spawn, so a success fixture on a loaded runner needs this headroom.
    const PROVIDER_DEADLINE: Duration = Duration::from_secs(10);
    struct Fixture {
        root: PathBuf,
        state: DaemonState,
    }
    impl Fixture {
        fn new(timeout: Duration) -> Self {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(".tmp")
                .join(format!(
                    "environment-wire-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            fs::create_dir_all(root.parent().unwrap()).unwrap();
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            for directory in ["config", "data", "cache"] {
                fs::create_dir(root.join(directory)).unwrap();
            }
            fs::write(root.join(".envrc"), "fixture\n").unwrap();
            let executable = flazsh_env::fixture_executable(
                &root.parent().unwrap().join("fixture-bin"),
                r#"#!/bin/sh
[ "$1" = export ] && [ "$2" = json ] || exit 77
case "$MODE" in
fail) printf '{"UNSAFE":"never"}'; exit 1 ;;
slow) /bin/sleep 0.15 ;;
timeout) /bin/sleep 2 ;;
large) printf '{"X":"'; /usr/bin/awk 'BEGIN { for(i=0;i<262130;i++) printf "a" }'; printf '"}'; exit ;;
chunks) printf '{"X":"'; /usr/bin/awk 'BEGIN { for(i=0;i<18000;i++) printf "a" }'; printf '"}'; exit ;;
esac
printf '%s' '{"SET":"$(touch NEVER_EVALUATE)\n\t\u001b","DROP":null}'
"#,
            )
            .unwrap();
            let state = DaemonState::new(92);
            let mut config = Config::new(executable);
            config.timeout = timeout;
            state.environment.enable(config).unwrap();
            Self { root, state }
        }
        fn environment(&self, mode: &str) -> Vec<u8> {
            let mut bytes = Vec::new();
            for (name, value) in [
                ("MODE", OsString::from(mode)),
                ("HOME", self.root.clone().into_os_string()),
                ("DIRENV_CONFIG", self.root.join("config").into_os_string()),
                ("XDG_DATA_HOME", self.root.join("data").into_os_string()),
                ("XDG_CACHE_HOME", self.root.join("cache").into_os_string()),
                ("DROP", OsString::from("prior")),
                ("RAW", OsString::from_vec(vec![b'a', 255, b'\n'])),
            ] {
                netstring(&mut bytes, name.as_bytes()).unwrap();
                netstring(&mut bytes, value.as_bytes()).unwrap();
            }
            if mode == "chunks" {
                netstring(&mut bytes, b"BIG").unwrap();
                netstring(&mut bytes, &vec![255; 18000]).unwrap();
            }
            bytes
        }
        fn session(&self, token: &str) -> u64 {
            self.state.register_session_bytes(
                17,
                self.root.as_os_str().as_bytes(),
                String::new(),
                token.into(),
            )
        }
    }
    fn frame(
        operation: &str,
        token: &str,
        sequence: u64,
        generation: u64,
        extra: &[&[u8]],
    ) -> Frame {
        Frame {
            reqid: sequence,
            op: operation.into(),
            fields: [
                token.as_bytes().to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
                generation.to_string().into_bytes(),
            ]
            .into_iter()
            .chain(extra.iter().map(|b| b.to_vec()))
            .collect(),
        }
    }
    fn decoded(bytes: &[u8]) -> Frame {
        let mut frames = Vec::new();
        crate::framing::Parser::new(8320)
            .feed(bytes, |f| frames.push(f))
            .unwrap();
        assert_eq!(frames.len(), 1);
        frames.remove(0)
    }
    fn upload(fixture: &Fixture, session: u64, token: &str, generation: u64, mode: &str) -> Frame {
        let bytes = fixture.environment(mode);
        let begin = frame(
            "ENV_BEGIN",
            token,
            generation * 100,
            generation,
            &[
                fixture.root.as_os_str().as_bytes(),
                b"7",
                bytes.len().to_string().as_bytes(),
            ],
        );
        assert_eq!(
            decoded(&dispatch(&begin, session, &fixture.state)).field_str(4),
            Some("building")
        );
        for (n, chunk) in bytes.chunks(CHUNK).enumerate() {
            let part = frame(
                "ENV_PART",
                token,
                generation * 100 + n as u64 + 1,
                generation,
                &[(n * CHUNK).to_string().as_bytes(), chunk],
            );
            assert_eq!(
                decoded(&dispatch(&part, session, &fixture.state)).field_str(4),
                Some("building")
            );
        }
        frame(
            "ENV_RESOLVE",
            token,
            generation * 100 + 90,
            generation,
            &[b"0"],
        )
    }
    async fn completed(fixture: &Fixture, session: u64, request: &Frame) -> Frame {
        let mut updates = fixture.state.environment.subscribe();
        assert_eq!(
            decoded(&dispatch(request, session, &fixture.state)).field_str(4),
            Some("pending")
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), updates.recv())
                .await
                .unwrap()
                .unwrap(),
            session
        );
        decoded(&dispatch(request, session, &fixture.state))
    }
    #[test]
    fn snapshot_codec_preserves_non_utf8_and_rejects_duplicates_nul_and_truncation() {
        let mut bytes = Vec::new();
        netstring(&mut bytes, b"NAME").unwrap();
        netstring(&mut bytes, &[255, b'\n', b'\t']).unwrap();
        assert_eq!(
            decode_environment(&bytes)
                .unwrap()
                .get("NAME")
                .unwrap()
                .as_bytes(),
            &[255, b'\n', b'\t']
        );
        let mut duplicate = bytes.clone();
        duplicate.extend(&bytes);
        assert!(decode_environment(&duplicate).is_none());
        assert!(decode_environment(b"1:A,1:\0,").is_none());
        bytes.pop();
        assert!(decode_environment(&bytes).is_none());
    }
    #[tokio::test]
    async fn ready_notifications_and_failed_timeout_oversize_are_never_applicable() {
        for mode in ["ok", "fail", "timeout", "large"] {
            // Only the timeout case needs a deliberately short deadline. Giving
            // successful subprocess startup that same budget flakes under load.
            let timeout = if mode == "timeout" {
                Duration::from_millis(80)
            } else {
                PROVIDER_DEADLINE
            };
            let fixture = Fixture::new(timeout);
            let session = fixture.session("owner");
            let request = upload(&fixture, session, "owner", 1, mode);
            let response = completed(&fixture, session, &request).await;
            if mode == "ok" {
                assert_eq!(response.op, "ENV_DIFF", "{response:?}");
                assert_eq!(response.field_str(4), Some("fresh"));
                let mut records = response.fields[9].as_slice();
                assert_eq!(take_netstring(&mut records), Some(b"unset".as_slice()));
                assert_eq!(take_netstring(&mut records), Some(b"DROP".as_slice()));
                assert_eq!(take_netstring(&mut records), Some(b"set".as_slice()));
                assert_eq!(take_netstring(&mut records), Some(b"SET".as_slice()));
                assert!(take_netstring(&mut records)
                    .unwrap()
                    .starts_with(b"$(touch NEVER_EVALUATE)"));
                assert!(!fixture.root.join("NEVER_EVALUATE").exists());
            } else {
                assert_eq!(response.op, "ENV_STATUS");
                assert_eq!(response.field_str(4), Some("failed"), "mode={mode}");
            }
            fixture.state.drop_session(session);
            assert!(fixture
                .state
                .environment
                .inner
                .lock()
                .transactions
                .is_empty());
        }
    }
    #[tokio::test]
    async fn old_generations_cwd_and_cross_session_cannot_expose_diff() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let owner = fixture.session("owner");
        let other = fixture.session("other");
        let first = upload(&fixture, owner, "owner", 1, "slow");
        assert_eq!(
            decoded(&dispatch(&first, owner, &fixture.state)).field_str(4),
            Some("pending")
        );
        assert_eq!(
            decoded(&dispatch(&first, other, &fixture.state)).op,
            "ERROR"
        );
        let next = upload(&fixture, owner, "owner", 2, "ok");
        let old_begin = frame(
            "ENV_BEGIN",
            "owner",
            100,
            1,
            &[fixture.root.as_os_str().as_bytes(), b"7", b"0"],
        );
        assert_eq!(
            decoded(&dispatch(&old_begin, owner, &fixture.state)).field_str(4),
            Some("stale")
        );
        assert_eq!(completed(&fixture, owner, &next).await.op, "ENV_DIFF");
        assert_eq!(
            decoded(&dispatch(&first, owner, &fixture.state)).field_str(4),
            Some("missing")
        );
        fixture.state.set_cwd(owner, "/changed");
        assert_eq!(
            decoded(&dispatch(&next, owner, &fixture.state)).field_str(4),
            Some("missing")
        );
        fixture.state.drop_session(owner);
        fixture.state.drop_session(other);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(fixture
            .state
            .environment
            .ready(owner, &fixture.state)
            .is_none());
        assert!(fixture
            .state
            .environment
            .inner
            .lock()
            .transactions
            .is_empty());
    }
    #[tokio::test]
    async fn bounds_reject_oversize_parts_and_limit_global_reservations() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let mut sessions = Vec::new();
        for n in 0..MAX_TRANSACTIONS + 1 {
            let token = format!("session{n}");
            let session = fixture.session(&token);
            sessions.push(session);
            let begin = frame(
                "ENV_BEGIN",
                &token,
                1,
                1,
                &[
                    fixture.root.as_os_str().as_bytes(),
                    b"0",
                    MAX_BYTES.to_string().as_bytes(),
                ],
            );
            assert_eq!(
                decoded(&dispatch(&begin, session, &fixture.state)).field_str(4),
                Some(if n < MAX_TRANSACTIONS {
                    "building"
                } else {
                    "busy"
                })
            );
        }
        for session in sessions {
            fixture.state.drop_session(session);
        }
        assert_eq!(fixture.state.environment.active.load(Ordering::Acquire), 0);
        let session = fixture.session("owner");
        let huge = frame(
            "ENV_BEGIN",
            "owner",
            1,
            1,
            &[
                fixture.root.as_os_str().as_bytes(),
                b"0",
                (MAX_BYTES + 1).to_string().as_bytes(),
            ],
        );
        assert_eq!(
            decoded(&dispatch(&huge, session, &fixture.state)).field_str(4),
            Some("invalid")
        );
        let request = upload(&fixture, session, "owner", 2, "ok");
        let invalid = frame("ENV_PART", "owner", 290, 2, &[b"0", &vec![b'x'; CHUNK + 1]]);
        assert_eq!(
            decoded(&dispatch(&invalid, session, &fixture.state)).field_str(4),
            Some("invalid")
        );
        assert_eq!(
            decoded(&dispatch(&request, session, &fixture.state)).field_str(4),
            Some("missing")
        );
    }
    #[tokio::test]
    async fn complete_multichunk_snapshots_and_diffs_keep_epoch_and_frame_bounds() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let session = fixture.session("chunks");
        let mut request = upload(&fixture, session, "chunks", 1, "chunks");
        let first = completed(&fixture, session, &request).await;
        assert_eq!(first.op, "ENV_DIFF");
        let total = number::<usize>(&first, 7).unwrap();
        assert!(total > CHUNK * 2 && total <= MAX_BYTES);
        let mut bytes = first.fields[9].clone();
        while bytes.len() < total {
            request.fields[4] = bytes.len().to_string().into_bytes();
            let encoded = dispatch(&request, session, &fixture.state);
            assert!(encoded.len() <= 8192);
            let response = decoded(&encoded);
            assert_eq!(response.fields.len(), 10);
            assert_eq!(number::<usize>(&response, 8), Some(bytes.len()));
            assert_eq!(response.field_str(6), Some("7"));
            bytes.extend_from_slice(&response.fields[9]);
        }
        assert_eq!(bytes.len(), total);
        let mut records = bytes.as_slice();
        assert_eq!(take_netstring(&mut records), Some(b"set".as_slice()));
        assert_eq!(take_netstring(&mut records), Some(b"X".as_slice()));
        assert_eq!(take_netstring(&mut records).unwrap(), vec![b'a'; 18000]);
        assert!(records.is_empty());
        let old_epoch = frame(
            "ENV_BEGIN",
            "chunks",
            300,
            2,
            &[fixture.root.as_os_str().as_bytes(), b"6", b"0"],
        );
        assert_eq!(
            decoded(&dispatch(&old_epoch, session, &fixture.state)).field_str(4),
            Some("stale")
        );
        assert_eq!(
            decoded(&dispatch(&request, session, &fixture.state)).field_str(4),
            Some("missing")
        );
        assert_eq!(fixture.state.environment.active.load(Ordering::Acquire), 0);
    }
    #[test]
    fn longest_cwd_prefix_and_chunk_still_fit_one_frame() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let cwd = [b"/".as_slice(), &vec![b'x'; 4095]].concat();
        let token = "t".repeat(128);
        let session = fixture
            .state
            .register_session_bytes(17, &cwd, String::new(), token.clone());
        let begin = frame(
            "ENV_BEGIN",
            &token,
            u64::MAX,
            u64::MAX,
            &[&cwd, u64::MAX.to_string().as_bytes(), b"6000"],
        );
        assert_eq!(
            decoded(&dispatch(&begin, session, &fixture.state)).field_str(4),
            Some("building")
        );
        fixture
            .state
            .environment
            .inner
            .lock()
            .transactions
            .get_mut(&session)
            .unwrap()
            .phase = Phase::Ready(vec![b'x'; 6000]);
        let mut resolve = frame("ENV_RESOLVE", &token, u64::MAX, u64::MAX, &[b"0"]);
        let response = dispatch(&resolve, session, &fixture.state);
        assert!(response.len() <= 8192);
        assert_eq!(decoded(&response).fields[9].len(), OUTPUT_CHUNK);
        resolve.fields[1] = vec![b'0'; 8000];
        let invalid = dispatch(&resolve, session, &fixture.state);
        assert!(invalid.len() <= 8192);
        assert_eq!(decoded(&invalid).op, "ERROR");
    }
    #[tokio::test]
    async fn expired_or_disconnected_pending_work_cannot_restore_builder_memory() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let session = fixture.session("owner");
        let request = upload(&fixture, session, "owner", 1, "slow");
        fixture
            .state
            .environment
            .inner
            .lock()
            .transactions
            .get_mut(&session)
            .unwrap()
            .started = Instant::now() - TTL - Duration::from_secs(1);
        assert_eq!(
            decoded(&dispatch(&request, session, &fixture.state)).field_str(4),
            Some("missing")
        );
        assert_eq!(fixture.state.environment.active.load(Ordering::Acquire), 0);
        let next = upload(&fixture, session, "owner", 2, "slow");
        assert_eq!(
            decoded(&dispatch(&next, session, &fixture.state)).field_str(4),
            Some("pending")
        );
        fixture.state.drop_session(session);
        assert!(fixture
            .state
            .environment
            .inner
            .lock()
            .transactions
            .is_empty());
        // The cancelled builder is reaped asynchronously; a fixed sleep raced it under CI load.
        let deadline = Instant::now() + Duration::from_secs(5);
        while fixture.state.environment.active.load(Ordering::Acquire) != 0 {
            assert!(
                Instant::now() < deadline,
                "a cancelled builder was never reaped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fixture
            .state
            .environment
            .ready(session, &fixture.state)
            .is_none());
    }
    async fn wire(stream: &mut tokio::net::UnixStream, request: Option<&Frame>) -> Frame {
        if let Some(request) = request {
            let fields: Vec<_> = request.fields.iter().map(Vec::as_slice).collect();
            let mut bytes = Vec::new();
            encode(&mut bytes, request.reqid, &request.op, &fields);
            stream.write_all(&bytes).await.unwrap();
        }
        let mut parser = crate::framing::Parser::new(8320);
        let mut result = None;
        while result.is_none() {
            let mut byte = [0];
            tokio::time::timeout(Duration::from_secs(3), stream.read_exact(&mut byte))
                .await
                .unwrap()
                .unwrap();
            parser.feed(&byte, |f| result = Some(f)).unwrap();
        }
        result.unwrap()
    }
    #[tokio::test]
    async fn daemon_connection_upload_notification_chunks_and_disconnect() {
        let fixture = Fixture::new(PROVIDER_DEADLINE);
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let state = fixture.state.clone();
        let task =
            tokio::spawn(async move { crate::transport::handle_connection(server, state).await });
        let hello = frame(
            "HELLO",
            "wire",
            0,
            1,
            &[b"1", b"env", b"17", fixture.root.as_os_str().as_bytes()],
        );
        assert!(wire(&mut client, Some(&hello))
            .await
            .field_str(5)
            .unwrap()
            .split(',')
            .any(|c| c == "env"));
        let bytes = fixture.environment("ok");
        let begin = frame(
            "ENV_BEGIN",
            "wire",
            1,
            1,
            &[
                fixture.root.as_os_str().as_bytes(),
                b"2",
                bytes.len().to_string().as_bytes(),
            ],
        );
        assert_eq!(
            wire(&mut client, Some(&begin)).await.field_str(4),
            Some("building")
        );
        let part = frame("ENV_PART", "wire", 2, 1, &[b"0", &bytes]);
        assert_eq!(
            wire(&mut client, Some(&part)).await.field_str(4),
            Some("building")
        );
        let resolve = frame("ENV_RESOLVE", "wire", 3, 1, &[b"0"]);
        assert_eq!(
            wire(&mut client, Some(&resolve)).await.field_str(4),
            Some("pending")
        );
        assert_eq!(wire(&mut client, None).await.field_str(4), Some("ready"));
        let diff = wire(&mut client, Some(&resolve)).await;
        assert_eq!(diff.op, "ENV_DIFF");
        assert_eq!(diff.fields[5], fixture.root.as_os_str().as_bytes());
        drop(client);
        task.await.unwrap().unwrap();
        assert_eq!(fixture.state.session_count(), 0);
        assert!(fixture
            .state
            .environment
            .inner
            .lock()
            .transactions
            .is_empty());
    }
}
