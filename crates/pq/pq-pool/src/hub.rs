//! Open-source model hub: content-addressed model manifests.
//!
//! A model is a directory of files (safetensors, gguf, config, tokenizer, README model card).
//! Its manifest lists every file with size and BLAKE3 hash; `model_id = BLAKE3(canonical manifest)`.
//! The id is therefore the content: anyone can mirror the files, and a download is accepted only
//! if every file matches the manifest the chain registered.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Hash32;

/// Manifest format version (part of the hashed content).
pub const MANIFEST_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// Relative path with `/` separators.
    pub path: String,
    pub size: u64,
    /// BLAKE3 of the file contents, hex.
    pub blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelManifest {
    pub version: u32,
    /// Sorted by path.
    pub files: Vec<ManifestFile>,
}

impl ModelManifest {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Canonical bytes: compact JSON of the sorted manifest (field order is fixed by the struct).
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut m = self.clone();
        m.files.sort_by(|a, b| a.path.cmp(&b.path));
        serde_json::to_vec(&m).expect("manifest serializes")
    }

    pub fn model_id(&self) -> Hash32 {
        let mut h = blake3::Hasher::new_derive_key("penumbra2 model manifest v1");
        h.update(&self.canonical_bytes());
        *h.finalize().as_bytes()
    }

    /// Parse and check that the bytes are canonical (so the id of what we parsed is the id of the bytes).
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, String> {
        let m: ModelManifest = serde_json::from_slice(bytes).map_err(|e| format!("manifest: {e}"))?;
        if m.canonical_bytes() != bytes {
            return Err("manifest is not in canonical form".into());
        }
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != MANIFEST_VERSION {
            return Err(format!("unsupported manifest version {}", self.version));
        }
        if self.files.is_empty() {
            return Err("manifest has no files".into());
        }
        let mut prev: Option<&str> = None;
        for f in &self.files {
            if f.path.is_empty() || f.path.starts_with('/') || f.path.split('/').any(|c| c.is_empty() || c == "." || c == "..") || f.path.contains('\\') {
                return Err(format!("unsafe path {:?}", f.path));
            }
            if prev.map_or(false, |p| p >= f.path.as_str()) {
                return Err("files not sorted or duplicated".into());
            }
            if f.blake3.len() != 64 || hex::decode(&f.blake3).is_err() {
                return Err(format!("bad hash for {}", f.path));
            }
            prev = Some(&f.path);
        }
        Ok(())
    }
}

/// Streaming BLAKE3 of a file: `(hex hash, size)`.
pub fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((h.finalize().to_hex().to_string(), size))
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue; // .git, .cache, ...
        }
        let ft = e.file_type()?;
        if ft.is_dir() {
            walk(root, &p, out)?;
        } else if ft.is_file() {
            out.push(p.strip_prefix(root).expect("under root").to_path_buf());
        }
    }
    Ok(())
}

/// Build the manifest of a local model directory (hidden files and directories are skipped).
pub fn manifest_of_dir(root: &Path) -> std::io::Result<ModelManifest> {
    let mut paths = Vec::new();
    walk(root, root, &mut paths)?;
    let mut files = Vec::with_capacity(paths.len());
    for rel in paths {
        let (blake3, size) = hash_file(&root.join(&rel))?;
        let path = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
        files.push(ManifestFile { path, size, blake3 });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let m = ModelManifest { version: MANIFEST_VERSION, files };
    m.validate().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(m)
}

/// Check a local directory against a manifest: every listed file present with matching size and hash.
pub fn verify_dir(root: &Path, m: &ModelManifest) -> Result<(), String> {
    m.validate()?;
    for f in &m.files {
        let (h, size) = hash_file(&root.join(&f.path)).map_err(|e| format!("{}: {e}", f.path))?;
        if size != f.size || h != f.blake3 {
            return Err(format!("{} does not match the manifest", f.path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_content_addressed() {
        let d = std::env::temp_dir().join(format!("pq-hub-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join("config.json"), b"{\"hidden\":4096}").unwrap();
        std::fs::write(d.join("sub/model.safetensors"), vec![7u8; 3_000_000]).unwrap();
        std::fs::write(d.join(".git/HEAD"), b"ignored").unwrap();

        let m = manifest_of_dir(&d).unwrap();
        assert_eq!(m.files.len(), 2);
        assert_eq!(m.files[1].path, "sub/model.safetensors");
        assert_eq!(m.total_bytes(), 3_000_000 + 15);
        let id = m.model_id();
        assert_eq!(ModelManifest::from_canonical_bytes(&m.canonical_bytes()).unwrap().model_id(), id);
        verify_dir(&d, &m).unwrap();

        // any byte change is a different model, and fails verification against the old manifest
        std::fs::write(d.join("config.json"), b"{\"hidden\":4097}").unwrap();
        assert!(verify_dir(&d, &m).is_err());
        assert_ne!(manifest_of_dir(&d).unwrap().model_id(), id);

        // traversal paths and non-canonical encodings are refused
        let mut evil = m.clone();
        evil.files[0].path = "../etc/passwd".into();
        assert!(evil.validate().is_err());
        let pretty = serde_json::to_vec_pretty(&m).unwrap();
        assert!(ModelManifest::from_canonical_bytes(&pretty).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
