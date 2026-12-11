//! Bounded, versioned files. The digest covers the exact on-disk JSON bytes.
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;

pub const LIMIT: usize = 128 * 1024 * 1024;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    ensure!(file.metadata()?.len() <= LIMIT as u64, "file too large");
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "file too large");
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    backend: String,
    kind: String,
    code: String,
    model: i64,
    sha256: String,
}

struct LimitedBody(Vec<u8>);

impl Write for LimitedBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > LIMIT - self.0.len() {
            return Err(io::Error::other("saved data exceeds size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn save<T: Serialize>(path: &Path, kind: &str, code: &str, model: i64, data: &T) -> Result<()> {
    save_with(path, kind, code, model, data, || Ok(()))
}

fn save_with<T: Serialize>(
    path: &Path,
    kind: &str,
    code: &str,
    model: i64,
    data: &T,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut body = LimitedBody(Vec::new());
    serde_json::to_writer(&mut body, data).context("invalid or oversized saved data")?;
    let body = body.0;
    let header = Header {
        format: 1,
        backend: crate::compute::CODE_VERSION.into(),
        kind: kind.into(),
        code: code.into(),
        model,
        sha256: digest(&body),
    };
    let prefix = serde_json::to_vec(&header)?;
    ensure!(body.len() + prefix.len() + 1 <= LIMIT, "file too large");
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(&prefix)?;
    tmp.write_all(b"\n")?;
    tmp.write_all(&body)?;
    tmp.as_file().sync_all()?;
    before_commit()?;
    tmp.persist(path)?;
    File::open(dir)?
        .sync_all()
        .context("sync checkpoint directory")?;
    Ok(())
}

pub fn load<T: DeserializeOwned>(path: &Path, kind: &str, code: &str, model: i64) -> Result<T> {
    let bytes = read(path)?;
    let Some(n) = bytes.iter().take(1024).position(|b| *b == b'\n') else {
        bail!("missing file header")
    };
    let h: Header = serde_json::from_slice(&bytes[..n]).context("invalid header")?;
    ensure!(
        h.format == 1 && h.kind == kind && h.backend == crate::compute::CODE_VERSION,
        "unsupported file kind or version"
    );
    ensure!(
        h.code == code && h.model == model,
        "code or model version mismatch"
    );
    let body = &bytes[n + 1..];
    ensure!(digest(body) == h.sha256, "file checksum mismatch");
    Ok(serde_json::from_slice(body).context("invalid saved data")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previous_checkpoint_survives_failed_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state");
        save(&path, "checkpoint", "code", 1, &123)?;
        let failed = save_with(&path, "checkpoint", "code", 1, &456, || {
            bail!("interrupted")
        });
        assert!(failed.is_err());
        assert_eq!(load::<i32>(&path, "checkpoint", "code", 1)?, 123);
        assert!(load::<i32>(&path, "checkpoint", "code", 2).is_err());
        assert!(load::<i32>(&path, "journal", "code", 1).is_err());
        let mut bytes = read(&path)?;
        bytes.pop();
        std::fs::write(&path, bytes)?;
        assert!(load::<i32>(&path, "checkpoint", "code", 1).is_err());
        Ok(())
    }
}
