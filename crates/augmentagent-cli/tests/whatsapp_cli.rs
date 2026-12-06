use std::process::Command;

#[test]
fn whatsapp_subscription_and_allowlist_commands_persist_policy() {
    let temp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_augmentagent"))
            .current_dir(temp.path())
            .env("AUGMENTAGENT_DB", temp.path().join("agent.db"))
            .args(args)
            .output()
            .unwrap()
    };

    let subscribe = run(&[
        "whatsapp",
        "subscribe",
        "15555550123@s.whatsapp.net",
        "--mode",
        "digest",
        "--name",
        "Example chat",
    ]);
    assert!(
        subscribe.status.success(),
        "{}",
        String::from_utf8_lossy(&subscribe.stderr)
    );
    assert!(String::from_utf8_lossy(&subscribe.stdout).contains("mode=digest"));

    let inbound = run(&["whatsapp", "allow-inbound", "15555550123@s.whatsapp.net"]);
    assert!(
        inbound.status.success(),
        "{}",
        String::from_utf8_lossy(&inbound.stderr)
    );

    let outbound = run(&["whatsapp", "allow-outbound", "15555550123@s.whatsapp.net"]);
    assert!(
        outbound.status.success(),
        "{}",
        String::from_utf8_lossy(&outbound.stderr)
    );

    let subscriptions = run(&["whatsapp", "subscriptions", "--json"]);
    assert!(
        subscriptions.status.success(),
        "{}",
        String::from_utf8_lossy(&subscriptions.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&subscriptions.stdout).unwrap();
    assert_eq!(rows[0]["platform"], "whatsapp");
    assert_eq!(rows[0]["mode"], "digest");
};
