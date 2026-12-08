//! Fetching a catalogue model: stream to `.part`, hash while writing, rename
//! only when the SHA-256 matches.
//!
//! The rename-after-verify is what lets `Model::is_installed` trust a file's
//! size: nothing reaches the final name without passing the hash, so a
//! truncated download or a captive-portal HTML page can never be loaded by the
//! core as a model.

use crate::catalog::Model;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// One pinned file: where from, where to, and what it must hash to.
///
/// A whisper model is one of these; a wake word is three (the two shared
/// feature models and its classifier), fetched in order as one download.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: String,
    pub dest: PathBuf,
    pub bytes: u64,
    pub sha256: &'static str,
}

impl From<&Model> for Target {
    fn from(model: &Model) -> Target {
        Target {
            url: model.url(),
            dest: model.path(),
            bytes: model.bytes,
            sha256: model.sha256,
        }
    }
}

impl Target {
    /// Present at the pinned size. Only a verified file is ever renamed to
    /// its final name, so the size is enough.
    pub fn is_present(&self) -> bool {
        std::fs::metadata(&self.dest)
            .map(|m| m.len() == self.bytes)
            .unwrap_or(false)
    }
}

pub enum Progress {
    /// Bytes so far, of the catalogue size.
    Bytes(u64, u64),
    Done,
    Failed(String),
    Cancelled,
}

/// Download on a worker thread, reporting through `tx`. Setting `cancel`
/// stops it at the next chunk and removes the partial file. Files already
/// present are skipped, so a wake word whose feature models are shared with
/// another costs only its classifier.
pub fn spawn(targets: Vec<Target>, tx: async_channel::Sender<Progress>, cancel: Arc<AtomicBool>) {
    let name = targets
        .last()
        .and_then(|t| t.dest.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    std::thread::Builder::new()
        .name(format!("download {name}"))
        .spawn(move || {
            let pending: Vec<Target> = targets.into_iter().filter(|t| !t.is_present()).collect();
            let total: u64 = pending.iter().map(|t| t.bytes).sum();
            let mut before = 0;
            for target in &pending {
                match fetch(target, before, total, &tx, &cancel) {
                    Progress::Done => before += target.bytes,
                    other => {
                        let _ = tx.send_blocking(other);
                        return;
                    }
                }
            }
            let _ = tx.send_blocking(Progress::Done);
        })
        .expect("spawn download thread");
}

fn fetch(
    target: &Target,
    before: u64,
    total: u64,
    tx: &async_channel::Sender<Progress>,
    cancel: &AtomicBool,
) -> Progress {
    let Some(dir) = target.dest.parent() else {
        return Progress::Failed(format!("{} has no folder", target.dest.display()));
    };
    if let Err(err) = std::fs::create_dir_all(dir) {
        return Progress::Failed(format!("cannot create {}: {err}", dir.display()));
    }
    let mut part = target.dest.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = (|| -> Result<bool, String> {
        let response = ureq::get(&target.url)
            .call()
            .map_err(|e| format!("download failed: {e}"))?;
        let mut body = response.into_body().into_reader();
        let mut file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut done: u64 = 0;
        let mut last_report = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let n = body
                .read(&mut buf)
                .map_err(|e| format!("download interrupted: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            done += n as u64;
            // Report every ~1 MB rather than every chunk: the UI only needs
            // to move a progress bar, not to wake 4,000 times for a 1 GB file.
            if done - last_report >= 1 << 20 {
                last_report = done;
                let _ = tx.send_blocking(Progress::Bytes(before + done, total));
            }
        }
        file.sync_all().map_err(|e| e.to_string())?;
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if hex != target.sha256 {
            return Err(format!(
                "the download did not match the catalogue (got {} bytes, sha256 {}…)",
                done,
                &hex[..12]
            ));
        }
        std::fs::rename(&part, &target.dest).map_err(|e| e.to_string())?;
        Ok(true)
    })();
    match result {
        Ok(true) => Progress::Done,
        Ok(false) => {
            let _ = std::fs::remove_file(&part);
            Progress::Cancelled
        }
        Err(message) => {
            let _ = std::fs::remove_file(&part);
            Progress::Failed(message)
        }
    }
}
