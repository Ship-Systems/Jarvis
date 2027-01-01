//! Default-off, offline comparison of correction-derived prompt inputs.
//! No activation, embedding, publication, or claim about model-output equality.
use crate::{Embedding, ModelId};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub model: ModelId,
    /// Pinned weights/preprocessing revision, not just a model display name.
    pub revision: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub source_hash: String,
    pub vector_source_hash: String,
    pub space: Space,
    pub vector: Option<Embedding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prototype {
    pub record: Record,
    pub action: String,
    pub source_revision: String,
    /// Explicit owner confirmation evidence; generated labels are not eligible.
    pub owner_confirmation: Option<String>,
    pub correction_version: String,
    pub correction_text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProtectedReference {
    pub record: Record,
    pub owner_confirmation: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub selector_version: String,
    pub space: Space,
    pub prototypes: Vec<Prototype>,
    pub references: Vec<ProtectedReference>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Config {
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub prototype_id: String,
    pub correction_version: String,
    pub content_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Radius {
    pub snapshot_id: String,
    pub prototype_id: String,
    pub reference_ids: Vec<String>,
    /// None means disabled (no references, or zero separation).
    pub radius: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Uncovered {
    pub id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayReceipt {
    pub id: String,
    pub evidence: Option<String>,
    pub failure: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub enabled: bool,
    pub old_id: String,
    pub candidate_id: String,
    pub old_hash: String,
    pub candidate_hash: String,
    pub history_hash: String,
    pub total: usize,
    pub covered: usize,
    pub changed: Vec<String>,
    /// Certificates only for unchanged correction selection in these snapshots.
    pub unchanged: Vec<String>,
    pub uncovered: Vec<Uncovered>,
    pub radii: Vec<Radius>,
    pub replays: Vec<ReplayReceipt>,
    /// Usable radii, complete coverage and fixture replay; never activation approval.
    pub complete: bool,
}

/// Implementations return a body-free evidence identifier, not generated text.
pub trait OfflineReplay {
    fn replay(
        &mut self,
        id: &str,
        old: &Option<Selection>,
        candidate: &Option<Selection>,
    ) -> Result<String>;
}

impl<F> OfflineReplay for F
where
    F: FnMut(&str, &Option<Selection>, &Option<Selection>) -> Result<String>,
{
    fn replay(
        &mut self,
        id: &str,
        old: &Option<Selection>,
        candidate: &Option<Selection>,
    ) -> Result<String> {
        self(id, old, candidate)
    }
}

fn present(value: &str) -> bool {
    !value.trim().is_empty()
}

fn confirmed(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(present)
}

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

fn validate_space(space: &Space) -> Result<()> {
    ensure!(
        space.model.dim > 0
            && present(&space.model.provider)
            && present(&space.model.model)
            && present(&space.revision),
        "missing embedding identity"
    );
    Ok(())
}

fn validate_record(record: &Record, space: &Space) -> Result<()> {
    ensure!(
        present(&record.id) && present(&record.source_hash),
        "missing source identity"
    );
    ensure!(
        record.source_hash == record.vector_source_hash,
        "stale source hash"
    );
    ensure!(&record.space == space, "mixed embedding identities");
    let vector = record
        .vector
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing vector"))?;
    ensure!(vector.len() == space.model.dim, "invalid dimension");
    ensure!(vector.iter().all(|v| v.is_finite()), "nonfinite vector");
    let norm: f64 = vector.iter().map(|v| f64::from(*v).powi(2)).sum();
    ensure!((norm - 1.0).abs() <= 1e-5, "vector is not normalized");
    Ok(())
}

fn unique<'a>(ids: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = HashSet::new();
    for id in ids {
        ensure!(present(id) && seen.insert(id), "missing or duplicate ID");
    }
    Ok(())
}

/// Euclidean distance; cosine thresholds are deliberately not used as radii.
pub fn distance(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
        .sum::<f64>()
        .sqrt()
}

pub fn derive_radii(snapshot: &Snapshot) -> Result<Vec<Radius>> {
    validate_space(&snapshot.space)?;
    ensure!(
        present(&snapshot.id) && present(&snapshot.selector_version),
        "missing snapshot identity"
    );
    unique(snapshot.prototypes.iter().map(|p| p.record.id.as_str()))?;
    unique(snapshot.references.iter().map(|r| r.record.id.as_str()))?;
    for reference in &snapshot.references {
        ensure!(
            confirmed(&reference.owner_confirmation),
            "missing protected owner confirmation"
        );
        validate_record(&reference.record, &snapshot.space)?;
    }
    snapshot
        .prototypes
        .iter()
        .map(|prototype| {
            ensure!(
                confirmed(&prototype.owner_confirmation)
                    && present(&prototype.action)
                    && present(&prototype.source_revision),
                "missing correction provenance"
            );
            ensure!(
                present(&prototype.correction_version) && present(&prototype.correction_text),
                "missing correction identity"
            );
            validate_record(&prototype.record, &snapshot.space)?;
            let radius = snapshot
                .references
                .iter()
                .map(|r| {
                    distance(
                        prototype.record.vector.as_ref().unwrap(),
                        r.record.vector.as_ref().unwrap(),
                    ) / 2.0
                })
                .min_by(f64::total_cmp)
                .filter(|r| *r > 0.0);
            Ok(Radius {
                snapshot_id: snapshot.id.clone(),
                prototype_id: prototype.record.id.clone(),
                reference_ids: snapshot
                    .references
                    .iter()
                    .map(|r| r.record.id.clone())
                    .collect(),
                radius,
            })
        })
        .collect()
}

/// Nearest enabled prototype wins even when it excludes the input.
/// Radii must be derived from this immutable snapshot with `derive_radii`.
pub fn select(snapshot: &Snapshot, radii: &[Radius], vector: &[f32]) -> Option<Selection> {
    let (prototype, distance, radius) = snapshot
        .prototypes
        .iter()
        .zip(radii)
        .filter_map(|(p, r)| {
            r.radius.map(|radius| {
                (
                    p,
                    distance(p.record.vector.as_ref().unwrap(), vector),
                    radius,
                )
            })
        })
        .min_by(|(a, da, _), (b, db, _)| {
            da.total_cmp(db).then_with(|| a.record.id.cmp(&b.record.id))
        })?;
    (distance < radius).then(|| Selection {
        prototype_id: prototype.record.id.clone(),
        correction_version: prototype.correction_version.clone(),
        content_hash: hex::encode(Sha256::digest(prototype.correction_text.as_bytes())),
    })
}

/// Inputs are pre-embedded, immutable manifests. Invalid snapshots return an
/// error; unusable history records remain explicitly uncovered. Disabled calls
/// return before validation, hashing, geometry, or collaborator invocation.
pub fn assess(
    config: Config,
    old: &Snapshot,
    candidate: &Snapshot,
    history: &[Record],
    mut replay: Option<&mut dyn OfflineReplay>,
) -> Result<Report> {
    if !config.enabled {
        return Ok(Report::default());
    }
    ensure!(
        old.space == candidate.space,
        "mixed snapshot embedding identities"
    );
    unique(history.iter().map(|r| r.id.as_str()))?;
    let old_radii = derive_radii(old)?;
    let candidate_radii = derive_radii(candidate)?;
    let mut report = Report {
        enabled: true,
        old_id: old.id.clone(),
        candidate_id: candidate.id.clone(),
        old_hash: digest(old)?,
        candidate_hash: digest(candidate)?,
        history_hash: digest(&history)?,
        total: history.len(),
        radii: old_radii.iter().chain(&candidate_radii).cloned().collect(),
        ..Report::default()
    };
    for item in history {
        if let Err(error) = validate_record(item, &old.space) {
            report.uncovered.push(Uncovered {
                id: item.id.clone(),
                reason: error.to_string(),
            });
            continue;
        }
        report.covered += 1;
        let vector = item.vector.as_ref().unwrap();
        let before = select(old, &old_radii, vector);
        let after = select(candidate, &candidate_radii, vector);
        if before == after {
            report.unchanged.push(item.id.clone());
            continue;
        }
        report.changed.push(item.id.clone());
        let (evidence, failure) = match replay.as_deref_mut() {
            Some(replay) => match replay.replay(&item.id, &before, &after) {
                Ok(receipt) if present(&receipt) => (Some(receipt), None),
                Ok(_) => (None, Some("empty evidence".into())),
                Err(_) => (None, Some("replay failed".into())),
            },
            None => (None, Some("replay unavailable".into())),
        };
        report.replays.push(ReplayReceipt {
            id: item.id.clone(),
            evidence,
            failure,
        });
    }
    report.complete = !history.is_empty()
        && report.radii.iter().all(|r| r.radius.is_some())
        && report.uncovered.is_empty()
        && report.replays.iter().all(|r| r.evidence.is_some());
    Ok(report)
}
