//! Explicit, author-reviewed input contract. No source tracing oracle is claimed.
use crate::{hash, Result};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

const MAGIC: &[u8] = b"flazsh-dependencies-v1\0";
const MAX_ROOTS: usize = 256;
const MAX_ENTRIES: usize = 50_000;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_MANIFEST: u64 = 1024 * 1024;

pub struct Contract {
    roots: Vec<PathBuf>,
    digest: String,
    store: PathBuf,
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(path)
}

// Resolve existing ancestors too: a missing root below a symlink still has an identity.
fn resolved(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or("dependency root cannot be resolved")?;
            Ok(resolved(parent)?.join(path.file_name().ok_or("invalid dependency root")?))
        }
        Err(_) => Err("dependency path cannot be resolved".into()),
    }
}

struct Snapshot<'a> {
    bytes: Vec<u8>,
    entries: usize,
    active: BTreeSet<PathBuf>,
    store: &'a Path,
}
impl Snapshot<'_> {
    fn visit(&mut self, path: &Path, depth: usize) -> Result<()> {
        self.entries += 1;
        if depth > 64 || self.entries > MAX_ENTRIES || self.bytes.len() > MAX_BYTES {
            return Err("dependency snapshot budget exceeded".into());
        }
        let real = resolved(path)?;
        if real.starts_with(self.store) || self.store.starts_with(&real) {
            return Err("dependency inputs overlap generation store".into());
        }
        field(&mut self.bytes, path.as_os_str().as_bytes());
        field(&mut self.bytes, real.as_os_str().as_bytes());
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.bytes.push(b'm');
                return Ok(());
            }
            Err(_) => return Err("dependency metadata unavailable".into()),
        };
        self.bytes
            .extend_from_slice(&metadata.permissions().mode().to_be_bytes());
        if metadata.file_type().is_symlink() {
            self.bytes.push(b'l');
            let target =
                fs::read_link(path).map_err(|e| format!("dependency symlink unavailable: {e}"))?;
            field(&mut self.bytes, target.as_os_str().as_bytes());
            let target = if target.is_absolute() {
                target
            } else {
                path.parent().ok_or("invalid symlink parent")?.join(target)
            };
            // Symlinks may use '..'; canonicalization of existing ancestors handles those.
            self.visit(&target, depth + 1)?;
        } else if metadata.is_dir() {
            self.bytes.push(b'd');
            if !self.active.insert(real.clone()) {
                return Err("dependency symlink directory cycle".into());
            }
            let mut children = Vec::new();
            for entry in
                fs::read_dir(path).map_err(|e| format!("dependency directory unavailable: {e}"))?
            {
                if children.len() >= MAX_ENTRIES.saturating_sub(self.entries) {
                    return Err("dependency snapshot budget exceeded".into());
                }
                children.push(
                    entry
                        .map_err(|e| format!("dependency directory unavailable: {e}"))?
                        .path(),
                );
            }
            children.sort();
            field(&mut self.bytes, &(children.len() as u64).to_be_bytes());
            for child in children {
                self.visit(&child, depth + 1)?;
            }
            self.active.remove(&real);
        } else if metadata.is_file() {
            self.bytes.push(b'f');
            let remaining = MAX_BYTES.saturating_sub(self.bytes.len());
            if metadata.len() > remaining as u64 {
                return Err("dependency snapshot budget exceeded".into());
            }
            let mut content = Vec::new();
            File::open(path)
                .map_err(|e| format!("dependency file unavailable: {e}"))?
                .take(remaining as u64 + 1)
                .read_to_end(&mut content)
                .map_err(|e| format!("dependency file unavailable: {e}"))?;
            if content.len() > remaining {
                return Err("dependency snapshot budget exceeded".into());
            }
            field(&mut self.bytes, &content);
        } else if real == Path::new("/dev/null") {
            // Plugin managers `source /dev/null`, so it is listed as an input; it has no content.
            self.bytes.push(b'n');
        } else {
            return Err("unsupported dependency file type".into());
        }
        if self.bytes.len() > MAX_BYTES {
            return Err("dependency snapshot budget exceeded".into());
        }
        Ok(())
    }
}

impl Contract {
    pub fn discover(config: &Path, store: &Path) -> Result<Option<Self>> {
        let config = absolute(config)?;
        let mut name = config.as_os_str().to_os_string();
        name.push(".dependencies");
        let sidecar = PathBuf::from(name);
        match fs::symlink_metadata(&sidecar) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("dependency contract unavailable".into()),
        }
        if !fs::metadata(&sidecar)
            .map_err(|e| format!("dependency contract unavailable: {e}"))?
            .is_file()
        {
            return Err("dependency contract must be a regular file".into());
        }
        let file =
            File::open(&sidecar).map_err(|e| format!("dependency contract unavailable: {e}"))?;
        let mut text = String::new();
        file.take(MAX_MANIFEST + 1)
            .read_to_string(&mut text)
            .map_err(|e| format!("invalid dependency contract: {e}"))?;
        if text.len() as u64 > MAX_MANIFEST {
            return Err("dependency contract budget exceeded".into());
        }
        let mut roots = vec![config, sidecar];
        for line in text.lines().filter(|line| !line.is_empty()) {
            let path = Path::new(line);
            if !path.is_absolute()
                || line.contains('\0')
                || path.components().any(|part| part == Component::ParentDir)
            {
                return Err("dependency roots must be absolute paths".into());
            }
            roots.push(absolute(path)?);
            if roots.len() > MAX_ROOTS {
                return Err("dependency root budget exceeded".into());
            }
        }
        roots.sort();
        roots.dedup();
        let mut contract = Self {
            roots,
            digest: String::new(),
            store: store.to_owned(),
        };
        contract.digest = contract.snapshot()?;
        Ok(Some(contract))
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    fn snapshot(&self) -> Result<String> {
        let mut snapshot = Snapshot {
            bytes: MAGIC.to_vec(),
            entries: 0,
            active: BTreeSet::new(),
            store: &self.store,
        };
        for root in &self.roots {
            snapshot.visit(root, 0)?;
        }
        hash(&[snapshot.bytes])
    }

    pub fn validate(&self) -> Result<()> {
        if self.snapshot()? != self.digest {
            return Err("dependency inputs changed; rebuild required".into());
        }
        Ok(())
    }

    pub fn validate_fpath(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let bytes = bytes.strip_suffix(&[0]).ok_or("invalid fpath provenance")?;
        for item in bytes.split(|byte| *byte == 0) {
            let path = PathBuf::from(std::ffi::OsString::from_vec(item.to_vec()));
            if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
                return Err(
                    "relative or parent-traversing fpath is unsupported by dependency contract"
                        .into(),
                );
            }
            let path = absolute(&path)?;
            let mut adjacent = path.as_os_str().to_os_string();
            adjacent.push(".zwc");
            for candidate in [path, PathBuf::from(adjacent)] {
                if !self.roots.iter().any(|root| {
                    candidate == *root || (candidate.starts_with(root) && root.is_dir())
                }) {
                    return Err(
                        "fpath and adjacent digest candidates require declared dependency coverage"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        field(&mut bytes, self.digest.as_bytes());
        field(&mut bytes, self.store.as_os_str().as_bytes());
        for root in &self.roots {
            field(&mut bytes, root.as_os_str().as_bytes());
        }
        bytes
    }

    pub fn verify(generation: &Path) -> Result<()> {
        if !generation.is_dir() {
            return Err(format!("no generation at {}", generation.display()).into());
        }
        let mut bytes = Vec::new();
        File::open(generation.join("dependencies.manifest"))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => "generation was built without a .dependencies \
                    sidecar; write one with `flazsh-build deps CONFIG > CONFIG.dependencies` \
                    and rebuild"
                    .to_string(),
                _ => format!("generation has no readable dependency contract: {e}"),
            })?
            .take(MAX_MANIFEST + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("dependency manifest unavailable: {e}"))?;
        if bytes.len() as u64 > MAX_MANIFEST || !bytes.starts_with(MAGIC) {
            return Err("invalid dependency manifest".into());
        }
        let mut rest = &bytes[MAGIC.len()..];
        fn take<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8]> {
            let size = rest.get(..8).ok_or("invalid dependency manifest")?;
            let size = usize::try_from(u64::from_be_bytes(size.try_into()?))?;
            let value = rest
                .get(8..)
                .and_then(|tail| tail.get(..size))
                .ok_or("invalid dependency manifest")?;
            *rest = &rest[8 + size..];
            Ok(value)
        }
        let digest = std::str::from_utf8(take(&mut rest)?)
            .map_err(|e| format!("invalid dependency digest: {e}"))?
            .to_owned();
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid dependency digest".into());
        }
        let store = PathBuf::from(std::ffi::OsString::from_vec(take(&mut rest)?.to_vec()));
        let mut roots = Vec::new();
        while !rest.is_empty() {
            roots.push(absolute(&PathBuf::from(std::ffi::OsString::from_vec(
                take(&mut rest)?.to_vec(),
            )))?);
            if roots.len() > MAX_ROOTS {
                return Err("dependency root budget exceeded".into());
            }
        }
        if roots.len() < 2 || !store.is_absolute() {
            return Err("invalid dependency manifest".into());
        }
        Self {
            roots,
            digest,
            store,
        }
        .validate()
    }
}
