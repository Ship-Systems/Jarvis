//! #3643 — from a recorded source deletion to an owner decision.
//!
//! [`scan`] turns due deletion events into pending reviews, outside the
//! transaction that deleted the source. [`decide`] applies one owner
//! decision: nothing here changes a page on its own, and a removal is applied
//! only to the exact page the review last saw.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path};

use anyhow::{Context, Result};
use augmentagent_store::source_deletions::{ClaimLocation, ClaimReview, ClaimReviewStatus};
use augmentagent_store::Store;

use crate::person_save::{save_person_page_locked, SaveError};
use crate::source_claims::{
    find_claims, remove_claim, replace_claim, text_hash, Claim, Refusal, Source,
};

/// Machine-managed, and rewritten by their own producers.
const SKIP_DIRS: &[&str] = &["journal"];
/// Derived files, and the append-only log, which states no facts.
const SKIP_FILES: &[&str] = &["index.md", "log.md"];
const EVENTS_PER_SCAN: usize = 100;

/// What the owner chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Keep,
    Remove,
    /// Replace the claim whose hash starts with `shown` (the text the owner
    /// was shown) by `text`.
    Edit {
        shown: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done {
        page: String,
        status: ClaimReviewStatus,
    },
    NoSuchReview,
    AlreadySettled(ClaimReviewStatus),
    /// The page changed since the review last looked. Nothing was written;
    /// the review now points at the page as it is.
    PageChanged {
        page: String,
    },
    /// The claim is no longer on the page.
    Gone {
        page: String,
    },
    /// This claim can only be changed by hand.
    ByHand {
        page: String,
    },
    Empty,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub events: usize,
    pub queued: usize,
    pub gone: usize,
    /// Pages that could not be read. The second scan tries them again.
    pub unreadable: usize,
}

/// Every page of the wiki, in path order. Symlinks are not followed.
fn pages(root: &Path, unreadable: &mut usize) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![String::new()];
    while let Some(dir) = dirs.pop() {
        let entries = std::fs::read_dir(root.join(&dir))
            .with_context(|| format!("reading wiki directory {dir:?}"))?;
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                *unreadable += 1;
                continue;
            };
            let kind = entry.file_type()?;
            let rel = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if name.starts_with('.') || dir.is_empty() && SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            if kind.is_dir() {
                dirs.push(rel);
            } else if kind.is_file()
                && name.ends_with(".md")
                && !SKIP_FILES.contains(&name.as_str())
            {
                match std::fs::read_to_string(entry.path()) {
                    Ok(body) => drop(out.insert(rel, body)),
                    Err(_) => *unreadable += 1,
                }
            }
        }
    }
    Ok(out)
}

fn location(page: &str, page_hash: &str, claim: &Claim) -> ClaimLocation {
    ClaimLocation {
        page: page.to_string(),
        kind: claim.kind,
        claim_hash: claim.hash.clone(),
        page_hash: page_hash.to_string(),
        section: claim.section.map(String::from),
        line: claim.line as i64,
        other_sources: claim.other_sources as i64,
        removable: claim.removable,
    }
}

fn locate(page: &str, body: &str, source: Source<'_>) -> Vec<ClaimLocation> {
    let hash = text_hash(body);
    find_claims(body, source)
        .iter()
        .map(|c| location(page, &hash, c))
        .collect()
}

fn source_of(review: &ClaimReview) -> Source<'_> {
    Source {
        id: &review.source_id,
        platform: &review.platform,
    }
}

/// Point one pending review at its page as it is now (`None`: the page is
/// gone). A claim that is still there is only re-pointed when `repoint` is
/// set, since that accepts the page's other changes on the owner's behalf.
/// Returns whether the claim was gone, and how many others were queued
/// in its place.
fn refresh(
    store: &Store,
    review: &ClaimReview,
    body: Option<&str>,
    repoint: bool,
    now_ms: i64,
) -> Result<(bool, usize)> {
    let found = body.map_or_else(Vec::new, |b| locate(&review.at.page, b, source_of(review)));
    match found
        .iter()
        .find(|at| at.claim_hash == review.at.claim_hash)
    {
        Some(at) if *at == review.at || !repoint => Ok((false, 0)),
        Some(at) => {
            store.move_claim_review(review.id, at, now_ms)?;
            Ok((false, 0))
        }
        None => Ok((
            true,
            store.replace_gone_claim_review(review, &found, now_ms)?,
        )),
    }
}

/// Scan the wiki for every due deletion event and refresh the reviews that
/// are still open.
pub fn scan(store: &Store, root: &Path, now_ms: i64) -> Result<ScanReport> {
    let events = store.due_source_deletions(now_ms, EVENTS_PER_SCAN)?;
    let open = store.pending_claim_reviews()?;
    let mut report = ScanReport::default();
    if events.is_empty() && open.is_empty() {
        return Ok(report);
    }
    // A wiki that is not there now has not lost its claims.
    std::fs::read_dir(root).with_context(|| format!("reading wiki {}", root.display()))?;
    let pages = match events.is_empty() {
        true => BTreeMap::new(),
        false => pages(root, &mut report.unreadable)?,
    };
    for event in &events {
        let source = Source {
            id: &event.source_id,
            platform: &event.platform,
        };
        let found: Vec<ClaimLocation> = pages
            .iter()
            .flat_map(|(page, body)| locate(page, body, source))
            .collect();
        report.queued += store.finish_source_deletion_scan(event, &found, now_ms)?;
        report.events += 1;
    }
    for review in &open {
        let Ok(body) = read_page(root, &review.at.page) else {
            report.unreadable += 1;
            continue;
        };
        // Once the owner has the card, only their next press re-points it.
        let (gone, queued) = refresh(store, review, body.as_deref(), !review.notified, now_ms)?;
        report.gone += usize::from(gone);
        report.queued += queued;
    }
    Ok(report)
}

/// The page's text, or `None` when it is gone or is not a plain file inside
/// the wiki.
fn read_page(root: &Path, page: &str) -> Result<Option<String>> {
    let rel = Path::new(page);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Ok(None);
    }
    let mut path = root.to_path_buf();
    for part in rel.components() {
        path.push(part);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => return Ok(None),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {page}")),
        }
    }
    std::fs::read_to_string(&path)
        .map(Some)
        .with_context(|| format!("reading {page}"))
}

/// The claim as it is on the page now. `None` when it is gone. For the
/// owner's own eyes: a private modal or their terminal.
pub fn claim_text(root: &Path, review: &ClaimReview) -> Result<Option<String>> {
    let Some(body) = read_page(root, &review.at.page)? else {
        return Ok(None);
    };
    let claims = find_claims(&body, source_of(review));
    Ok(claims
        .into_iter()
        .find(|c| c.hash == review.at.claim_hash)
        .map(|c| c.text))
}

/// Replace `page`, unless it no longer reads `before`.
fn write_page(root: &Path, page: &str, before: &str, after: &str) -> Result<bool> {
    let path = root.join(page);
    // A person page must still resolve afterwards (#3658). `decide` holds the
    // page lock.
    if page.starts_with("people/") {
        return match save_person_page_locked(&path, Some(before), after, false) {
            Ok(()) => Ok(true),
            Err(SaveError::Changed) => Ok(false),
            Err(e) => Err(e).with_context(|| format!("writing {page}")),
        };
    }
    let tmp = path.with_extension(format!("md.{}.tmp", std::process::id()));
    let written = (|| -> Result<bool> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(after.as_bytes())?;
        file.set_permissions(path.symlink_metadata()?.permissions())?;
        file.sync_all()?;
        // Ingest writes pages without taking the page lock, so look again at
        // the last moment.
        if read_page(root, page)?.as_deref() != Some(before) {
            return Ok(false);
        }
        std::fs::rename(&tmp, &path)?;
        Ok(true)
    })();
    if !matches!(written, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {page}"))
}

/// Apply one owner decision. Callers check that it is the owner.
pub async fn decide(
    store: &Store,
    root: &Path,
    id: i64,
    decision: Decision,
    now_ms: i64,
) -> Result<Outcome> {
    let Some(review) = store.claim_review(id)? else {
        return Ok(Outcome::NoSuchReview);
    };
    let path = root.join(&review.at.page);
    crate::with_page_lock(&path, || async { apply(store, root, id, decision, now_ms) }).await
}

fn apply(store: &Store, root: &Path, id: i64, decision: Decision, now_ms: i64) -> Result<Outcome> {
    // Read again under the lock: another press may have settled it.
    let Some(review) = store.claim_review(id)? else {
        return Ok(Outcome::NoSuchReview);
    };
    if review.status != ClaimReviewStatus::Pending {
        return Ok(Outcome::AlreadySettled(review.status));
    }
    let page = review.at.page.clone();
    if decision == Decision::Keep {
        store.settle_claim_review(id, ClaimReviewStatus::Kept, None, now_ms)?;
        return Ok(Outcome::Done {
            page,
            status: ClaimReviewStatus::Kept,
        });
    }
    let body = read_page(root, &page)?;
    let (gone, _) = refresh(store, &review, body.as_deref(), true, now_ms)?;
    let (false, Some(body)) = (gone, body) else {
        return Ok(Outcome::Gone { page });
    };
    let (source, hash) = (source_of(&review), review.at.claim_hash.as_str());
    let changed = match &decision {
        // The owner saw a place on a page, so the page must be the same.
        Decision::Remove if text_hash(&body) != review.at.page_hash => {
            return Ok(Outcome::PageChanged { page });
        }
        Decision::Remove => {
            remove_claim(&body, source, hash).map(|after| (after, ClaimReviewStatus::Removed, None))
        }
        // The owner saw the claim itself, so that is what must be the same.
        Decision::Edit { shown, .. } if shown.is_empty() || !hash.starts_with(shown.as_str()) => {
            return Ok(Outcome::PageChanged { page });
        }
        Decision::Edit { text, .. } => replace_claim(&body, source, hash, text)
            .map(|(after, new)| (after, ClaimReviewStatus::Edited, Some(new))),
        Decision::Keep => unreachable!("settled above"),
    };
    let (after, status, new_hash) = match changed {
        Ok(changed) => changed,
        Err(Refusal::Empty) => return Ok(Outcome::Empty),
        Err(Refusal::Missing) => return Ok(Outcome::Gone { page }),
        Err(Refusal::NotRemovable | Refusal::NotEditable) => return Ok(Outcome::ByHand { page }),
    };
    if !write_page(root, &page, &body, &after)? {
        return Ok(Outcome::PageChanged { page });
    }
    store.settle_claim_review(id, status, new_hash.as_deref(), now_ms)?;
    // Our own write is not a change the page's other reviews should trip on.
    for other in store
        .pending_claim_reviews()?
        .iter()
        .filter(|r| r.at.page == page)
    {
        refresh(
            store,
            other,
            Some(&after),
            other.at.page_hash == text_hash(&body),
            now_ms,
        )?;
    }
    // The catalog quotes a summary line from each page.
    crate::rebuild_index(root, &|id| store.evidence_first_seen_at(id).ok().flatten())
        .context("the page was changed, but the wiki index was not rebuilt")?;
    Ok(Outcome::Done { page, status })
}
