//! The one way Rust code writes a person page (#3658).
//!
//! A page whose front matter does not parse is skipped by
//! [`IdentityIndex`](crate::IdentityIndex), so the person silently stops
//! resolving. Every writer therefore checks its result here before the file
//! changes, and refuses to overwrite an edit it has not seen.
//!
//! Page locks are per process. Another process can still write between the
//! comparison and the rename; the page it leaves is valid either way.

use std::io::{self, Write};
use std::path::Path;

use crate::identity::page_facts;
use crate::locks::lock_page_sync;

/// Why a page may not be saved. Says what is wrong, never quotes the page:
/// this is logged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PageProblem {
    #[error("the front matter does not parse{}", .line.map(|l| format!(" (line {l})")).unwrap_or_default())]
    Unparseable { line: Option<usize> },
    /// The platforms of the identities the page would no longer list.
    #[error("it would lose an identity ({})", .0.join(", "))]
    LostIdentity(Vec<&'static str>),
    #[error("it would lose `kind:`")]
    LostKind,
    #[error("a new page needs `kind:`")]
    MissingKind,
    #[error("a new page needs `name:`")]
    MissingName,
}

/// Why [`save_person_page`] left the file as it was.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("person page not saved: {0}")]
    Rejected(#[from] PageProblem),
    /// Someone else wrote the page after it was read. Read it again and
    /// repeat the edit, or leave it to the job's next run.
    #[error("person page not saved: it changed since it was read")]
    Changed,
    #[error("person page not saved: another writer holds it")]
    Locked,
    #[error("person page not saved: {0}")]
    Io(#[from] io::Error),
}

impl SaveError {
    /// The page itself is the problem, not the disk: a batch logs this one
    /// and goes on.
    pub fn is_page_specific(&self) -> bool {
        !matches!(self, Self::Io(_))
    }
}

/// Whether a page may go from `before` (`None` for a new page) to `after`.
/// `unnamed` allows a new page without a `name:`, for someone whose name is
/// not known.
pub fn check_person_page(
    before: Option<&str>,
    after: &str,
    unnamed: bool,
) -> Result<(), PageProblem> {
    let new = page_facts(after).map_err(|e| PageProblem::Unparseable {
        line: e
            .downcast_ref::<serde_yaml_ng::Error>()
            .and_then(|e| Some(e.location()?.line())),
    })?;
    let Some(before) = before else {
        if !new.has_kind {
            return Err(PageProblem::MissingKind);
        }
        if !(new.has_name || unnamed || new.redirects) {
            return Err(PageProblem::MissingName);
        }
        return Ok(());
    };
    // A broken page has nothing left to protect: any repair is progress.
    let Ok(old) = page_facts(before) else {
        return Ok(());
    };
    if old.has_kind && !new.has_kind {
        return Err(PageProblem::LostKind);
    }
    // Turned into a redirect, its identities moved to the page it points to.
    let moved = new.redirects && !old.redirects;
    let mut lost: Vec<&'static str> =
        old.keys.iter().filter(|k| !new.keys.contains(k)).map(|k| k.kind).collect();
    lost.dedup();
    if !lost.is_empty() && !moved {
        return Err(PageProblem::LostIdentity(lost));
    }
    Ok(())
}

/// Replace the page at `path`, which held `before` when it was read (`None`:
/// there was no file), with `after`. Takes the page lock and writes through a
/// temporary file. On any error the file is as it was.
pub fn save_person_page(
    path: &Path,
    before: Option<&str>,
    after: &str,
    unnamed: bool,
) -> Result<(), SaveError> {
    check_person_page(before, after, unnamed)?;
    let _lock = lock_page_sync(path).ok_or(SaveError::Locked)?;
    replace(path, before, after)
}

/// [`save_person_page`] for a caller inside
/// [`with_page_lock`](crate::with_page_lock) on the same page.
pub fn save_person_page_locked(
    path: &Path,
    before: Option<&str>,
    after: &str,
    unnamed: bool,
) -> Result<(), SaveError> {
    check_person_page(before, after, unnamed)?;
    replace(path, before, after)
}

fn replace(path: &Path, before: Option<&str>, after: &str) -> Result<(), SaveError> {
    // Compared as bytes: a file that is not UTF-8 was never read as `before`.
    let current = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if current.as_deref() != before.map(str::as_bytes) {
        return Err(SaveError::Changed);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("md.save-{}.tmp", std::process::id()));
    let written = write_synced(&tmp, after, path).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    // The rename itself on disk, before a merge deletes the stub it came from.
    match path.parent() {
        Some(dir) => Ok(std::fs::File::open(dir)?.sync_all()?),
        None => Ok(()),
    }
}

/// `page` is the file this replaces, whose permissions carry over.
fn write_synced(path: &Path, text: &str, page: &Path) -> io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(text.as_bytes())?;
    if let Ok(old) = std::fs::metadata(page) {
        file.set_permissions(old.permissions())?;
    }
    file.sync_all()
}
