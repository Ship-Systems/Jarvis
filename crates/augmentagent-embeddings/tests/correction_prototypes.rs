use augmentagent_embeddings::correction_prototypes::*;

#[test]
fn offline_assessment_contract() {
    let space = Space {
        model: augmentagent_embeddings::ModelId {
            provider: "fixture".into(),
            model: "unit".into(),
            dim: 2,
        },
        revision: "1".into(),
    };
    let point = |angle: f32| vec![angle.cos(), angle.sin()];
    let record = |id: &str, angle| Record {
        id: id.into(),
        source_hash: "hash".into(),
        vector_source_hash: "hash".into(),
        space: space.clone(),
        vector: Some(point(angle)),
    };
    let prototype = |id: &str, angle| Prototype {
        record: record(id, angle),
        action: "revise".into(),
        source_revision: "1".into(),
        owner_confirmation: Some("owner-confirmed".into()),
        correction_version: "1".into(),
        correction_text: "Use the local correction.".into(),
    };
    let reference = |angle| ProtectedReference {
        record: record("reference", angle),
        owner_confirmation: Some("owner-confirmed".into()),
    };
    let snapshot = |id: &str, prototypes, references| Snapshot {
        id: id.into(),
        selector_version: "1".into(),
        space: space.clone(),
        prototypes,
        references,
    };
    let old = snapshot("old", vec![prototype("a", 0.0)], vec![reference(1.0)]);
    let candidate = snapshot(
        "candidate",
        vec![prototype("a", 0.0), prototype("b", 0.95)],
        vec![reference(1.0)],
    );
    let history = vec![record("item", 0.48)];
    let mut calls = Vec::new();
    let mut replay = |id: &str, _: &Option<Selection>, _: &Option<Selection>| {
        calls.push(id.to_string());
        Ok("fixture-receipt".into())
    };
    let report = assess(
        Config { enabled: true },
        &old,
        &candidate,
        &history,
        Some(&mut replay),
    )
    .unwrap();
    assert!(select(
        &old,
        &derive_radii(&old).unwrap(),
        history[0].vector.as_ref().unwrap()
    )
    .is_some());
    assert!(select(
        &candidate,
        &derive_radii(&candidate).unwrap(),
        history[0].vector.as_ref().unwrap()
    )
    .is_none());
    assert_eq!(report.changed, vec!["item"]);
    assert_eq!(calls, vec!["item"]);
    assert!(report.complete);
    assert!(
        (report.radii[0].radius.unwrap() - (2.0_f64 - 2.0 * (1.0_f64).cos()).sqrt() / 2.0).abs()
            < 1e-7
    );

    let mut revised = old.clone();
    revised.id = "revised".into();
    revised.prototypes[0].correction_text = "A revised local correction.".into();
    let report = assess(Config { enabled: true }, &old, &revised, &history, None).unwrap();
    assert_eq!(report.changed, vec!["item"]);
    assert!(!report.complete);
    assert_eq!(report.replays[0].evidence, None);

    let mut missing = record("missing", 0.0);
    missing.vector = None;
    let report = assess(
        Config { enabled: true },
        &old,
        &old,
        &[history[0].clone(), missing],
        None,
    )
    .unwrap();
    assert_eq!(report.unchanged, vec!["item"]);
    assert_eq!(report.uncovered.len(), 1);
    assert!(!report.complete);

    let mut invalid = old.clone();
    invalid.prototypes[0].owner_confirmation = None;
    assert!(assess(Config { enabled: true }, &invalid, &old, &history, None).is_err());
    for vector in [
        vec![0.0, 0.0],
        vec![f32::NAN, 0.0],
        vec![1.0],
        vec![2.0, 0.0],
    ] {
        invalid = old.clone();
        invalid.prototypes[0].record.vector = Some(vector);
        assert!(assess(Config { enabled: true }, &invalid, &old, &history, None).is_err());
    }
    invalid = old.clone();
    invalid.prototypes[0].record.vector_source_hash = "stale".into();
    assert!(assess(Config { enabled: true }, &invalid, &old, &history, None).is_err());
    invalid = old.clone();
    invalid.prototypes.push(invalid.prototypes[0].clone());
    assert!(assess(Config { enabled: true }, &invalid, &old, &history, None).is_err());

    let disabled = assess(
        Config::default(),
        &invalid,
        &old,
        &history,
        Some(&mut |_: &str, _: &Option<Selection>, _: &Option<Selection>| panic!("replay called")),
    )
    .unwrap();
    assert!(!disabled.enabled);
    assert!(disabled.changed.is_empty());

    let tied = snapshot(
        "tied",
        vec![prototype("z", 0.0), prototype("a", 0.0)],
        vec![reference(2.0)],
    );
    let radii = derive_radii(&tied).unwrap();
    assert_eq!(
        select(&tied, &radii, &point(0.0)).unwrap().prototype_id,
        "a"
    );
    let mut boundary = radii.clone();
    for radius in &mut boundary {
        radius.radius = Some(distance(&point(0.0), &point(0.4)));
    }
    assert!(select(&tied, &boundary, &point(0.4)).is_none());
    let absent = snapshot("absent", vec![prototype("a", 0.0)], vec![]);
    assert!(derive_radii(&absent).unwrap()[0].radius.is_none());
    let absent_report = assess(Config { enabled: true }, &absent, &absent, &history, None).unwrap();
    assert!(!absent_report.complete);
    let zero = snapshot("zero", vec![prototype("a", 0.0)], vec![reference(0.0)]);
    assert!(derive_radii(&zero).unwrap()[0].radius.is_none());
    let mut mixed = old.clone();
    mixed.prototypes[0].record.space.revision = "other".into();
    assert!(assess(Config { enabled: true }, &mixed, &old, &history, None).is_err());
    mixed = old.clone();
    mixed.references[0].owner_confirmation = None;
    assert!(assess(Config { enabled: true }, &mixed, &old, &history, None).is_err());

    let history_many = vec![
        record("first", 0.48),
        record("second", 0.1),
        record("third", 0.2),
    ];
    let mut replayed = Vec::new();
    let mut partial = |id: &str, _: &Option<Selection>, _: &Option<Selection>| {
        replayed.push(id.to_string());
        match id {
            "first" => Ok("receipt".into()),
            "second" => anyhow::bail!("synthetic failure"),
            _ => Ok(String::new()),
        }
    };
    let report = assess(
        Config { enabled: true },
        &old,
        &revised,
        &history_many,
        Some(&mut partial),
    )
    .unwrap();
    assert_eq!(replayed, vec!["first", "second", "third"]);
    assert_eq!(report.changed.len(), 3);
    assert_eq!(report.replays.len(), 3);
    assert!(!report.complete);
    assert!(report.replays[1].failure.is_some());
    assert!(report.replays[2].failure.is_some());
    assert_eq!(
        report.total,
        report.changed.len() + report.unchanged.len() + report.uncovered.len()
    );
    assert_ne!(report.old_hash, report.candidate_hash);
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("Use the local correction."));
    assert!(!serialized.contains("A revised local correction."));
    let report = assess(Config { enabled: true }, &old, &old, &[], None).unwrap();
    assert!(!report.complete);
}
