use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

mod dependencies;
mod gc;
mod refresh;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn shell_path(path: &Path) -> Result<String> {
    Ok(quote(path.to_str().ok_or("paths must be valid UTF-8")?))
}

fn hash(parts: &[Vec<u8>]) -> Result<String> {
    let mut child = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start shasum: {e}"))?;
    {
        let mut input = child.stdin.take().ok_or("hash stdin unavailable")?;
        input.write_all(b"flazsh-build-v1\0")?;
        for part in parts {
            input.write_all(&(part.len() as u64).to_be_bytes())?;
            input.write_all(part)?;
        }
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err("shasum failed".into());
    }
    let text = String::from_utf8(output.stdout)?;
    let digest = text.split_whitespace().next().ok_or("missing hash")?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid hash".into());
    }
    Ok(digest.to_owned())
}

fn contains_process_id(bytes: &[u8], pid: &[u8]) -> bool {
    bytes.windows(pid.len()).enumerate().any(|(start, window)| {
        window == pid
            && (start == 0 || !bytes[start - 1].is_ascii_digit())
            && (start + pid.len() == bytes.len() || !bytes[start + pid.len()].is_ascii_digit())
    })
}

struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        // Only our unique staging directory is removed. Published generations
        // are immutable and never garbage-collected by this command.
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reads `promoted.names` ("FLAGS NAME" lines) and each copied source, then
/// removes the source directory. Returns (flags, name, bytes) sorted by name.
fn promoted_autoloads(stage: &Path, contract: bool) -> Result<Vec<(String, String, Vec<u8>)>> {
    let names = stage.join("promoted.names");
    if !names.exists() {
        return Ok(Vec::new());
    }
    if !contract {
        return Err(
            "autoload promotion requires a dependency contract (.dependencies sidecar)".into(),
        );
    }
    let mut promoted = Vec::new();
    for line in fs::read_to_string(&names)?.lines() {
        let (flags, name) = line
            .split_once(' ')
            .ok_or("invalid promoted autoload record")?;
        if name.is_empty()
            || name.contains('/')
            || matches!(name, "." | "..")
            || !flags.bytes().all(|b| matches!(b, b'U' | b'z'))
        {
            return Err("promoted autoload name cannot identify a digest member".into());
        }
        promoted.push((
            flags.to_owned(),
            name.to_owned(),
            fs::read(stage.join("promoted").join(name))?,
        ));
    }
    promoted.sort_by(|a, b| a.1.cmp(&b.1));
    fs::remove_dir_all(stage.join("promoted"))?;
    Ok(promoted)
}

pub(crate) fn build(config: &Path, store: &Path) -> Result<PathBuf> {
    let input = config;
    let config = canonical(config)?;
    fs::create_dir_all(store).map_err(|error| format!("{}: {error}", store.display()))?;
    let store = canonical(store)?;
    let dependencies = dependencies::Contract::discover(input, &store)?;
    if dependencies.is_none() {
        eprintln!(
            "flazsh-build: warning: no {}.dependencies sidecar; verify and refresh will reject \
             this generation (write one with `flazsh-build deps`)",
            input.display()
        );
    }
    let generations = store.join("generations");
    fs::create_dir_all(&generations)?;
    // A generation is the user's own configuration: nobody else may read it.
    for dir in [&store, &generations] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let token = format!("{}-{stamp}", std::process::id());
    let stage = Stage(store.join(format!(".stage-{token}")));
    fs::create_dir(&stage.0)?;
    fs::set_permissions(&stage.0, fs::Permissions::from_mode(0o700))?;
    fs::write(stage.0.join("capture.zsh"), include_str!("capture.zsh"))?;
    let capture = Command::new("/bin/zsh")
        .args(["-dfi", "--"])
        .arg(stage.0.join("capture.zsh"))
        .arg(config)
        .arg(&stage.0)
        .stdin(Stdio::null())
        .output()?;
    // Configs may write secrets to stdout; do not copy their output into logs.
    if !capture.status.success() {
        // Only our own diagnostic prefix is exposed; arbitrary config output
        // remains private, since startup scripts sometimes print credentials.
        let stderr = String::from_utf8_lossy(&capture.stderr);
        let diagnostics: Vec<_> = stderr
            .lines()
            .filter(|line| {
                [
                    "uncaptured global:",
                    "uncaptured unset global:",
                    "uncaptured special config:",
                    "uncaptured special parameter:",
                    "process identity cannot be captured:",
                    "static global is missing, special, or readonly:",
                    "invalid static global name",
                    "unsupported module:",
                    "conflicting static/runtime global:",
                ]
                .iter()
                .any(|prefix| line.starts_with(prefix))
            })
            .collect();
        let diagnostic = if diagnostics.is_empty() {
            "inspect trusted config in an isolated shell".to_owned()
        } else {
            diagnostics.join("\n")
        };
        return Err(format!(
            "trusted configuration capture failed ({}): {diagnostic}",
            capture.status
        )
        .into());
    }
    if let Some(contract) = &dependencies {
        contract.validate_fpath(&fs::read(stage.0.join("fpath.inputs"))?)?;
        contract.validate()?;
        fs::write(stage.0.join("dependencies.manifest"), contract.encode())?;
    }
    // Names only: the capture never prints a value here.
    for line in String::from_utf8_lossy(&capture.stderr)
        .lines()
        .filter(|line| line.starts_with("not written, looks like a secret:"))
    {
        eprintln!("flazsh-build: warning: {line}");
    }
    fs::write(stage.0.join("compile.zsh"), include_str!("compile.zsh"))?;
    // A .zwc is only readable by the zsh version that wrote it, so compile with the zsh the panes run
    // (Apple /bin/zsh; panes are re-exec'd natively by ~/.zshenv, see the cutover docs).
    let compiled = Command::new("/bin/zsh")
        .args(["-dfi", "--"])
        .arg(stage.0.join("compile.zsh"))
        .arg(&stage.0)
        .stdin(Stdio::null())
        .output()?;
    if !compiled.status.success() {
        return Err(format!(
            "serialized function compilation failed ({})",
            compiled.status
        )
        .into());
    }
    fs::remove_file(stage.0.join("compile.zsh"))?;
    // Promoted autoload sources are hashed (their digest is not reproducible),
    // then removed: only the sealed digest and manifest belong to a generation.
    let promoted = promoted_autoloads(&stage.0, dependencies.is_some())?;
    let files = [
        "functions.zsh",
        "deferred.zsh",
        "globals.zsh",
        "state.zsh",
        "options.zsh",
        "zsh-version",
        "modules.zsh",
        "runtime-required.txt",
        "eager.names",
    ];
    let mut parts: Vec<Vec<u8>> = files
        .iter()
        .map(|f| fs::read(stage.0.join(f)))
        .collect::<io::Result<_>>()?;
    let capture_pid = fs::read_to_string(stage.0.join("capture-pid"))?;
    let capture_pid = capture_pid.trim().as_bytes();
    if capture_pid.is_empty()
        || parts
            .iter()
            .any(|part| contains_process_id(part, capture_pid))
    {
        return Err("capture contains literal build-process PID; use runtime expansion or an initialization adapter".into());
    }
    fs::remove_file(stage.0.join("capture-pid"))?;
    if dependencies.is_some() {
        parts.push(fs::read(stage.0.join("dependencies.manifest"))?);
        parts.push(fs::read(stage.0.join("fpath.inputs"))?);
        parts.push(include_bytes!("capture.zsh").to_vec());
        parts.push(include_bytes!("compile.zsh").to_vec());
        parts.push(include_bytes!("dependencies.rs").to_vec());
        parts.push(include_bytes!("main.rs").to_vec());
        parts.push(std::env::consts::ARCH.as_bytes().to_vec());
    }
    for (flags, name, source) in &promoted {
        parts.push(format!("promoted\0{flags}\0{name}").into_bytes());
        parts.push(source.clone());
    }
    // Loader policy affects generated init even when captured shell state is identical.
    // Keep prior immutable generations usable, but never reuse their old init.
    parts.push(b"flazsh-loader-absolute-providers-v4".to_vec());
    let names = fs::read_to_string(stage.0.join("functions.names"))?;
    if names
        .split_terminator('\n')
        .any(|name| name.contains('/') || matches!(name, "" | "." | ".."))
    {
        return Err("captured function name cannot identify a digest member".into());
    }
    let id = hash(&parts).map_err(|e| format!("hash captured state: {e}"))?;
    let generation = store.join("generations").join(&id);
    // Absolute autoload names bind lazily without eager -R digest searches or
    // a global fpath entry that would shadow later explicit provider reloads.
    let names = names
        .split_terminator('\n')
        .map(|name| shell_path(&generation.join("functions.zwc").join(name)))
        .collect::<Result<Vec<_>>>()?
        .join(" ");
    // Functions whose bodies other functions copy through $functions[...] load
    // now, so the copy is the body and not an autoload stub (see capture.zsh).
    let eager = fs::read_to_string(stage.0.join("eager.names"))?;
    let eager: Vec<&str> = eager.lines().filter(|name| !name.is_empty()).collect();
    if eager
        .iter()
        .any(|name| !names.contains(&format!("/{name}'")))
    {
        return Err("an eager function must be one the digest holds".into());
    }
    let eager_init = if eager.is_empty() {
        String::new()
    } else {
        let names = eager.iter().map(|name| quote(name)).collect::<Vec<_>>();
        format!("builtin autoload +X -- {} || return\n", names.join(" "))
    };
    let mut promoted_init = String::new();
    for flags in promoted
        .iter()
        .map(|(flags, ..)| flags.as_str())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let paths = promoted
            .iter()
            .filter(|(f, ..)| f == flags)
            .map(|(_, name, _)| shell_path(&generation.join("promoted.zwc").join(name)))
            .collect::<Result<Vec<_>>>()?
            .join(" ");
        let option = if flags.is_empty() {
            String::new()
        } else {
            format!("-{flags} ")
        };
        promoted_init.push_str(&format!("builtin autoload {option}-- {paths} || return\n"));
    }
    let init = format!(
        "# flazsh-build v1; immutable generation {id}\n\
         builtin unsetopt aliases\n\
         builtin source {} || return\n\
         builtin source {} || return\n\
         builtin source {} || return\n\
         builtin autoload -Uz -- {} || return\n\
         {}builtin source {} || return\n\
         {}builtin source {}\n",
        shell_path(&generation.join("modules.zsh"))?,
        shell_path(&generation.join("globals.zsh"))?,
        shell_path(&generation.join("state.zsh"))?,
        names,
        eager_init,
        shell_path(&generation.join("deferred.zsh"))?,
        promoted_init,
        shell_path(&generation.join("options.zsh"))?,
    );
    fs::write(stage.0.join("init.zsh"), init).map_err(|e| format!("write init: {e}"))?;
    fs::remove_file(stage.0.join("capture.zsh"))
        .map_err(|e| format!("remove capture helper: {e}"))?;
    // A generation becomes visible only after every file is synced.
    for entry in fs::read_dir(&stage.0)? {
        let path = entry?.path();
        // zcompile intentionally creates read-only digests. This private,
        // unpublished inode may be opened for fsync before sealing it again.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("prepare sync: {e}"))?;
        File::options()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("open sync: {e}"))?
            .sync_all()
            .map_err(|error| format!("sync {}: {error}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    }
    if generation.exists() {
        // Identical captures reuse the already published inode set.
    } else {
        match fs::rename(&stage.0, &generation) {
            Ok(()) => {
                // macOS needs a writable directory to update its parent link
                // when moving it into generations/. Seal before switching current.
                fs::set_permissions(&generation, fs::Permissions::from_mode(0o500))?;
            }
            Err(_) if generation.is_dir() => {} // Concurrent identical build.
            Err(error) => return Err(format!("publish generation: {error}").into()),
        }
        File::open(store.join("generations"))?
            .sync_all()
            .map_err(|e| format!("sync generations directory: {e}"))?;
    }
    if let Some(contract) = &dependencies {
        contract.validate()?;
    }
    let next = store.join(format!(".current-{token}"));
    symlink(Path::new("generations").join(&id), &next)?;
    fs::rename(&next, store.join("current"))?;
    File::open(&store)?
        .sync_all()
        .map_err(|e| format!("sync store directory: {e}"))?;
    // Best effort: superseded generations beyond live + previous that no live shell
    // maps are removed. A failure here must never fail the build.
    if let Ok(open) = gc::open_paths_of_zsh() {
        let _ = gc::generations(&store, &open);
    }
    Ok(generation)
}

/// Candidate dependency roots for a trusted input: every file it sources plus
/// every `fpath` directory, as absolute existing paths. Output is a starting
/// point for the author-reviewed `.dependencies` sidecar, one path per line.
fn probe_dependencies(config: &Path) -> Result<Vec<PathBuf>> {
    let config = canonical(config)?;
    let dir = std::env::temp_dir().join(format!("flazsh-probe-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let script = dir.join("probe.zsh");
    fs::write(&script, include_str!("probe.zsh"))?;
    let probe = Command::new("/bin/zsh")
        .args(["-dfi", "--"])
        .arg(&script)
        .arg(&config)
        .stdin(Stdio::null())
        .output();
    let _ = fs::remove_dir_all(&dir);
    let probe = probe?;
    if !probe.status.success() {
        return Err(format!("trusted configuration probe failed ({})", probe.status).into());
    }
    let stderr = String::from_utf8_lossy(&probe.stderr);
    let mut roots = std::collections::BTreeSet::new();
    for line in stderr.lines() {
        let path = if let Some(path) = line.strip_prefix("fpath:") {
            // The contract also covers each entry's adjacent `.zwc` candidate and
            // missing paths (recorded as sentinels), so declare both literally.
            let path = Path::new(path);
            if path.is_absolute() {
                roots.insert(path.to_owned());
                let mut adjacent = path.as_os_str().to_os_string();
                adjacent.push(".zwc");
                roots.insert(PathBuf::from(adjacent));
            }
            continue;
        } else if let Some(trace) = line
            .strip_prefix('+')
            .and_then(|l| l.strip_suffix("> <sourcetrace>"))
        {
            trace.rsplit_once(':').map_or(trace, |(file, _)| file)
        } else {
            continue;
        };
        let path = Path::new(path);
        if path.is_absolute()
            && path != config
            && fs::symlink_metadata(path).is_ok()
            && !is_compinit_dump(path)
        {
            roots.insert(path.to_owned());
        }
    }
    Ok(roots.into_iter().collect())
}

/// compinit sources its dump, but the dump is a cache any shell rewrites: Ubuntu's /etc/zsh/zshrc
/// re-dumps with the stock fpath on every interactive start, the build writes it back. As an input
/// it makes every refresh after a login fail with "dependency inputs changed".
fn is_compinit_dump(path: &Path) -> bool {
    let mut head = [0u8; 8];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok_and(|()| &head == b"#files: ")
}

const USAGE: &str = "usage: flazsh-build TRUSTED_ZSHRC STORE_DIRECTORY | verify GENERATION | refresh TRUSTED_ZSHRC STORE_DIRECTORY | agent-plist TRUSTED_ZSHRC STORE_DIRECTORY | gc FLAZSH_HOME | deps TRUSTED_ZSHRC";

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == "--help" || arg == "-h" || arg == "help")
    {
        println!("{USAGE}");
        return std::process::ExitCode::SUCCESS;
    }
    if args
        .first()
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("flazsh-build {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(code) => code,
        Err(error) if error.to_string() == USAGE => {
            eprintln!("{USAGE}");
            std::process::ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("flazsh-build: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// `fs::canonicalize` whose error names the path (io errors alone do not).
pub(crate) fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()).into())
}

fn run(args: &[std::ffi::OsString]) -> Result<std::process::ExitCode> {
    if args.len() == 2 && args[0] == "verify" {
        dependencies::Contract::verify(Path::new(&args[1]))?;
        println!("dependency inputs unchanged");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if args.len() == 2 && args[0] == "deps" {
        for root in probe_dependencies(Path::new(&args[1]))? {
            println!("{}", root.to_str().ok_or("paths must be valid UTF-8")?);
        }
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if args.len() == 2 && args[0] == "gc" {
        return gc::run(Path::new(&args[1]));
    }
    if args.len() == 3 && args[0] == "refresh" {
        return refresh::run(Path::new(&args[1]), Path::new(&args[2]));
    }
    if args.len() == 3 && args[0] == "agent-plist" {
        return refresh::agent_plist(Path::new(&args[1]), Path::new(&args[2]));
    }
    if args.len() != 2 {
        return Err(USAGE.into());
    }
    let generation = build(Path::new(&args[0]), Path::new(&args[1]))?;
    println!("{}", generation.display());
    Ok(std::process::ExitCode::SUCCESS)
}
