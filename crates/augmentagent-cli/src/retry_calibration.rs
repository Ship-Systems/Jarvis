//! Read-only evidence accounting; no certificate is accepted or issued.
use std::{collections::BTreeMap, fs, io::Read};
use serde::Deserialize;
use serde_json::json;

const FAMILIES: [&str; 4] = ["reply_dispatch", "provider_failover", "autoship_repair", "draft_research"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    version: u32,
    policy: String,
    model: String,
    window_start: i64,
    window_end: i64,
    receipts: Vec<Receipt>,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    group: String,
    family: String,
    original: String,
    replacement: String,
    complete: bool,
    redacted: bool,
    later_facts: bool,
    provenance: String,
    label: String,
    original_guard: String,
    replacement_guard: String,
    policy: String,
    model: String,
    partition: String,
    timestamp: i64,
}

fn load() -> Result<Option<Evidence>, ()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = augmentagent_channel_core::state_dir::state_dir()
        .ok_or(())?.join("retry-calibration.json");
    let file = match fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let meta = file.metadata().map_err(|_| ())?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0 || meta.len() > 1_048_576 {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes).map_err(|_| ())?;
    if bytes.len() > 1_048_576 { return Err(()); }
    let evidence: Evidence = serde_json::from_slice(&bytes).map_err(|_| ())?;
    if evidence.version != 1 || evidence.receipts.len() > 4096
        || evidence.policy.is_empty() || evidence.model.is_empty()
        || evidence.window_start > evidence.window_end {
        return Err(());
    }
    Ok(Some(evidence))
}

pub(crate) fn run(target: f64, window_days: u32) -> anyhow::Result<()> {
    anyhow::ensure!(target.is_finite() && target > 0.0 && target < 1.0
        && (1..=365).contains(&window_days), "invalid retry calibration parameters");
    let loaded = load();
    let status = match &loaded {
        Ok(None) => "missing", Ok(Some(_)) => "available", Err(()) => "rejected",
    };
    let mut counts = [[0usize; 5]; 4];
    if let Ok(Some(e)) = loaded {
        let now = chrono::Utc::now().timestamp();
        let seconds = i64::from(window_days) * 86400;
        let window_valid = e.window_end <= now && e.window_end >= now - seconds
            && e.window_start >= now - seconds;
        let mut groups: BTreeMap<&str, Vec<&Receipt>> = BTreeMap::new();
        for r in &e.receipts { groups.entry(&r.group).or_default().push(r); }
        for receipts in groups.values() {
            let r = receipts[0];
            let conflict = receipts.iter().any(|other| *other != r);
            for (i, family) in FAMILIES.iter().enumerate() {
                let relevant: Vec<_> = receipts.iter().filter(|r| r.family == *family).collect();
                if relevant.is_empty() { continue; }
                if relevant.iter().any(|r| r.original_guard == "passed" && r.replacement_guard == "failed") {
                    counts[i][4] += 1;
                }
                let valid = !conflict && window_valid && !r.group.is_empty()
                    && !r.original.is_empty() && !r.replacement.is_empty()
                    && r.original != r.replacement && r.complete && !r.redacted
                    && !r.later_facts && r.provenance == "paired_adjudication"
                    && r.policy == e.policy && r.model == e.model
                    && r.timestamp >= e.window_start && r.timestamp <= e.window_end
                    && matches!(r.partition.as_str(), "calibration" | "selection")
                    && matches!(r.original_guard.as_str(), "passed" | "failed" | "unknown")
                    && matches!(r.replacement_guard.as_str(), "passed" | "failed" | "unknown");
                let index = if valid {
                    match r.label.as_str() { "fixed" => 0, "spoiled" => 1, "unchanged" => 2, _ => 3 }
                } else { 3 };
                counts[i][index] += 1;
            }
        }
    }
    let families: Vec<_> = FAMILIES.iter().enumerate().map(|(i, family)| json!({
        "family":family,
        "mechanism":if i == 1 {"provider_error_recovery"} else {"answer_replacement"},
        "fixed":counts[i][0], "spoiled":counts[i][1], "unchanged":counts[i][2],
        "uncertain":counts[i][3], "spoiled_guard":counts[i][4],
        "certified_depth":null, "risk_bound":null,
        "certification_reason":"unavailable: paired correctness and selection-valid calibration not established"
    })).collect();
    println!("{}", json!({"evidence_status":status,"proposed_risk_target":target,
        "proposed_window_days":window_days,"families":families}));
    Ok(())
}
