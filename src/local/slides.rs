//! Preview a `.pptx` deck by converting it to PDF with the machine's own
//! LibreOffice, so the dashboard can show it with the PDF viewer.
//!
//! Local-only, like `crate::local::latex`: nothing is bundled, and a machine
//! without LibreOffice gets an install hint instead of a failed conversion.
//! Converted PDFs are cached by the source's path, size and mtime, so an agent
//! rewriting the deck in place invalidates its own preview.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::error::{anyhow, Result};
use crate::local::latex::run_with_timeout;
use crate::local::shell_env::find;

pub const PPTX_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.presentation";

const CONVERT_TIMEOUT: Duration = Duration::from_secs(120);
const CACHE_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// One LibreOffice process at a time: it keeps its profile directory locked.
static CONVERSION: Mutex<()> = Mutex::new(());

pub fn find_soffice() -> Option<PathBuf> {
    ["soffice", "libreoffice"]
        .into_iter()
        .find_map(find)
        .or_else(|| {
            [
                "/Applications/LibreOffice.app/Contents/MacOS/soffice",
                r"C:\Program Files\LibreOffice\program\soffice.exe",
                r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
            ]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
        })
}

pub fn install_hint() -> String {
    let command = if cfg!(target_os = "macos") {
        " (`brew install --cask libreoffice`)"
    } else {
        ""
    };
    format!(
        "Previewing slides needs LibreOffice on the machine running orx, and none was found. \
         Install LibreOffice{command}, then reopen this file."
    )
}

fn cache_dir() -> Result<PathBuf> {
    Ok(crate::config::cache_dir()
        .ok_or_else(|| anyhow!("could not find a cache directory for converted slides"))?
        .join("openresearch")
        .join("slides"))
}

fn cache_key(source: &Path, size: u64, modified: SystemTime) -> String {
    let nanos = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(source.to_string_lossy().as_bytes());
    hasher.update(size.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// LibreOffice opens a non-deck as plain text and "succeeds", which would
/// preview garbage as if it were slides.
pub fn ensure_deck(source: &Path) -> Result<()> {
    let mut magic = [0u8; 2];
    std::fs::File::open(source)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
        .map_err(|e| anyhow!("could not read {}: {e}", source.display()))?;
    if &magic != b"PK" {
        return Err(anyhow!(
            "{} is not a valid .pptx file (it is not a zip archive), so it cannot be previewed.",
            source.display()
        ));
    }
    Ok(())
}

/// The deck as a PDF, converting on a cache miss. Blocking: call from
/// `spawn_blocking`. A missing LibreOffice is reported before any work starts.
pub fn pdf_for(source: &Path) -> Result<PathBuf> {
    let metadata = std::fs::metadata(source)
        .map_err(|e| anyhow!("could not read {}: {e}", source.display()))?;
    let modified = metadata.modified().map_err(|e| {
        anyhow!(
            "could not read the modified time of {}: {e}",
            source.display()
        )
    })?;
    let dir = cache_dir()?;
    let pdf = dir.join(format!(
        "{}.pdf",
        cache_key(source, metadata.len(), modified)
    ));
    if pdf.is_file() {
        return Ok(pdf);
    }
    let soffice = find_soffice().ok_or_else(|| anyhow!(install_hint()))?;

    let _guard = CONVERSION.lock().unwrap_or_else(|e| e.into_inner());
    if pdf.is_file() {
        return Ok(pdf);
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| anyhow!("could not create {}: {e}", dir.display()))?;
    prune(&dir);

    // Converting a copy with a fixed ASCII name keeps odd file names away from
    // LibreOffice and keeps its output out of the user's artifacts.
    let staging = dir.join(format!("staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| anyhow!("could not create {}: {e}", staging.display()))?;
    let result = convert(&soffice, source, &staging, &dir, &pdf);
    let _ = std::fs::remove_dir_all(&staging);
    result.map(|()| pdf)
}

fn convert(soffice: &Path, source: &Path, staging: &Path, dir: &Path, pdf: &Path) -> Result<()> {
    let input = staging.join("deck.pptx");
    std::fs::copy(source, &input)
        .map_err(|e| anyhow!("could not copy {} to convert it: {e}", source.display()))?;
    // A private profile so a LibreOffice the user has open is left alone.
    let profile = dir.join("profile");
    std::fs::create_dir_all(&profile)
        .map_err(|e| anyhow!("could not create {}: {e}", profile.display()))?;
    let profile_url = url::Url::from_directory_path(&profile)
        .map_err(|()| anyhow!("{} is not an absolute path", profile.display()))?;

    let mut command = crate::process::command(soffice);
    command
        .arg(format!("-env:UserInstallation={profile_url}"))
        .args([
            "--headless",
            "--norestore",
            "--convert-to",
            "pdf",
            "--outdir",
        ])
        .arg(staging)
        .arg(&input);
    let run = run_with_timeout(command, "LibreOffice", CONVERT_TIMEOUT)?;
    let produced = staging.join("deck.pdf");
    if !run.ok || !produced.is_file() {
        let reason = if run.timed_out {
            format!(
                "LibreOffice took longer than {} seconds",
                CONVERT_TIMEOUT.as_secs()
            )
        } else {
            let tail: Vec<&str> = run.log.lines().rev().take(5).collect();
            format!(
                "LibreOffice could not convert it: {}",
                tail.into_iter().rev().collect::<Vec<_>>().join(" ")
            )
        };
        return Err(anyhow!("Could not preview {}. {reason}", source.display()));
    }
    std::fs::rename(&produced, pdf).map_err(|e| {
        anyhow!(
            "could not save the converted slides to {}: {e}",
            pdf.display()
        )
    })
}

/// Cached previews of decks that were rewritten or deleted would otherwise stay
/// forever. Best-effort: a failure leaves a stale file, nothing more.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > CACHE_MAX_AGE));
        if old && path.extension().is_some_and(|e| e == "pdf") {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_changes_when_the_deck_is_rewritten() {
        let path = Path::new("/p/deck.pptx");
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let base = cache_key(path, 100, t);
        assert_eq!(base, cache_key(path, 100, t));
        assert_ne!(base, cache_key(path, 101, t));
        assert_ne!(base, cache_key(path, 100, t + Duration::from_secs(1)));
        assert_ne!(base, cache_key(Path::new("/p/other.pptx"), 100, t));
    }

    #[test]
    fn only_zip_archives_are_treated_as_decks() {
        let dir = std::env::temp_dir().join(format!("orx-slides-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let deck = dir.join("deck.pptx");
        let notes = dir.join("notes.pptx");
        std::fs::write(&deck, b"PK\x03\x04rest").unwrap();
        std::fs::write(&notes, b"just text").unwrap();
        assert!(ensure_deck(&deck).is_ok());
        let error = ensure_deck(&notes).unwrap_err().to_string();
        assert!(error.contains("not a valid .pptx"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
