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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub enum Progress {
    /// Bytes so far, of the catalogue size.
    Bytes(u64, u64),
    Done,
    Failed(String),
    Cancelled,
}

/// Download on a worker thread, reporting through `tx`. Setting `cancel`
/// stops it at the next chunk and removes the partial file.
pub fn spawn(model: Model, tx: async_channel::Sender<Progress>, cancel: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name(format!("download {}", model.filename))
        .spawn(move || {
            let outcome = fetch(&model, &tx, &cancel);
            let _ = tx.send_blocking(outcome);
        })
        .expect("spawn download thread");
}

fn fetch(model: &Model, tx: &async_channel::Sender<Progress>, cancel: &AtomicBool) -> Progress {
    let dir = crate::catalog::models_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        return Progress::Failed(format!("cannot create {}: {err}", dir.display()));
    }
    let part = dir.join(format!("{}.part", model.filename));
    let result = (|| -> Result<bool, String> {
        let response = ureq::get(&model.url())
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
                let _ = tx.send_blocking(Progress::Bytes(done, model.bytes));
            }
        }
        file.sync_all().map_err(|e| e.to_string())?;
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if hex != model.sha256 {
            return Err(format!(
                "the download did not match the catalogue (got {} bytes, sha256 {}…)",
                done,
                &hex[..12]
            ));
        }
        std::fs::rename(&part, model.path()).map_err(|e| e.to_string())?;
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
