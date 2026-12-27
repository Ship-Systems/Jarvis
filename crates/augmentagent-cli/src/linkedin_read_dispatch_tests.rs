//! Parse real CLI arguments and invoke the same dispatcher used by main.
use super::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use wiremock::{matchers::method, Mock, MockServer};
#[path = "../../augmentagent-channel-linkedin/tests/support/mod.rs"]
mod support;

/// Parse on a thread with the binary's own stack size, as
/// imessage_fetch_attachment_tests does: clap builds the whole command tree,
/// which no longer fits beside these async tests on a 2 MiB test thread.
/// Every parse in this file goes through here.
fn parse_cli<I, T>(args: I) -> Cli
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || Cli::try_parse_from(args).unwrap())
        .unwrap()
        .join()
        .unwrap()
}

async fn run(
    reader: &augmentagent_channel_linkedin::archive::ArchiveReader,
    args: Vec<String>,
) -> Value {
    let cli = parse_cli(args);
    let Cmd::Linkedin { op } = cli.cmd else {
        panic!("wrong CLI route");
    };
    serde_json::from_str(&dispatch_linkedin_read(&op, reader).await.unwrap()).unwrap()
}

#[tokio::test]
async fn parsed_cli_reads_all_intro_threads_and_full_owner_replies() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(|r: &wiremock::Request| {
            let q = r.url.query_pairs().collect::<BTreeMap<_, _>>();
            if q.get("queryId").is_some_and(|q| q.contains("fb3eab")) {
                let variables = q["variables"].replace("%3A", ":");
                let i = variables
                    .split("thread:")
                    .nth(1)
                    .unwrap()
                    .split(',')
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                wiremock::ResponseTemplate::new(200).set_body_json(
                    json!({"data":{"messengerConversationsById":support::conversation(i)}}),
                )
            } else {
                support::respond(r)
            }
        })
        .mount(&server)
        .await;
    let reader = augmentagent_channel_linkedin::archive::ArchiveReader::for_test(
        support::auth(),
        server.uri(),
    )
    .unwrap();
    let base = vec![
        "augmentagent",
        "linkedin",
        "recent-dms",
        "--limit",
        "40",
        "--category",
        "PRIMARY_INBOX",
        "--json",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    let first = run(&reader, base.clone()).await;
    assert_eq!(first["schema_version"], 2);
    assert_eq!(first["conversations"].as_array().unwrap().len(), 40);
    assert_eq!(first["pages"], 2);
    assert_eq!(first["complete"], false);
    let manifest: Value = serde_json::from_str(include_str!(
        "../../augmentagent-channel-linkedin/tests/fixtures/archive_manifest.json"
    ))
    .unwrap();
    assert_eq!(
        first["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["urn"].clone())
            .collect::<Vec<_>>(),
        manifest["recent_40_ids"].as_array().unwrap().clone()
    );
    let mut continuation = base;
    continuation.extend([
        "--cursor".into(),
        first["next_cursor"].as_str().unwrap().into(),
    ]);
    let second = run(&reader, continuation).await;
    assert_eq!(second["complete"], true);
    let all = first["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .chain(second["conversations"].as_array().unwrap());
    let groups: BTreeSet<String> = all
        .filter(|c| {
            c["participants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["urn"] == "introducer-1")
        })
        .map(|c| c["urn"].as_str().unwrap().into())
        .collect();
    assert_eq!(
        groups,
        ["thread:2", "thread:22", "thread:42"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    for thread in groups {
        let base = vec![
            "augmentagent".into(),
            "linkedin".into(),
            "thread".into(),
            thread.clone(),
            "--max-pages".into(),
            "1".into(),
            "--json".into(),
        ];
        let mut cursor = None;
        let mut messages = BTreeMap::new();
        let mut exhausted = false;
        for _ in 0..4 {
            let mut args = base.clone();
            if let Some(cursor) = cursor {
                args.extend(["--cursor".into(), cursor]);
            }
            let page = run(&reader, args).await;
            assert_eq!(page["account_id"], format!("linkedin:{}", support::OWNER));
            for m in page["messages"].as_array().unwrap() {
                assert!(messages
                    .insert(m["urn"].as_str().unwrap().to_string(), m.clone())
                    .is_none());
            }
            if page["complete"] == true {
                exhausted = true;
                break;
            }
            cursor = Some(page["next_cursor"].as_str().unwrap().to_string());
        }
        assert!(exhausted);
        assert_eq!(messages.len(), 9);
        let i = thread
            .strip_prefix("thread:")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        for j in 0..9 {
            let m = &messages[&format!("message:{i}:{j}")];
            assert_eq!(m["body"], support::body(i, j));
            assert_eq!(m["from_me"], j % 3 == 2);
            assert_eq!(m["delivered_at_ms"], 1000 + j / 2);
        }
    }
    // 3 mailbox pages plus detail+history for each of 9 thread pages.
    assert_eq!(server.received_requests().await.unwrap().len(), 21);
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() == "GET"));
}

#[tokio::test]
async fn linkedin_thread_cross_page_copies_are_consistent_and_chronological() {
    for conflict in ["none", "body", "timestamp"] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(move |r: &wiremock::Request| {
                let q = r.url.query_pairs().collect::<BTreeMap<_, _>>();
                if r.url.path().ends_with("graphql") {
                    return wiremock::ResponseTemplate::new(200).set_body_json(
                        json!({"data":{"messengerConversationsById":support::conversation(2)}}),
                    );
                }
                let second = q.contains_key("nextCursor");
                let mut duplicate = json!({"backendUrn":"new","senderUrn":support::OWNER,"deliveredAt":2000,"body":{"text":"new body"}});
                if second && conflict == "body" { duplicate["body"]["text"] = json!("changed body"); }
                if second && conflict == "timestamp" { duplicate["deliveredAt"] = json!(2001); }
                let items = if second {
                    vec![duplicate, json!({"backendUrn":"old","senderUrn":"person:2","deliveredAt":1000,"body":{"text":"old body"}})]
                } else { vec![duplicate] };
                wiremock::ResponseTemplate::new(200).set_body_json(json!({"elements":items,"metadata":{"nextCursor":(!second).then_some("second")}}))
            })
            .mount(&server).await;
        let reader = augmentagent_channel_linkedin::archive::ArchiveReader::for_test(
            support::auth(),
            server.uri(),
        )
        .unwrap();
        let cli = parse_cli(["augmentagent", "linkedin", "thread", "thread:2", "--json"]);
        let Cmd::Linkedin { op } = cli.cmd else {
            panic!("wrong route")
        };
        let result = dispatch_linkedin_read(&op, &reader).await;
        if conflict == "none" {
            let result: Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(result["complete"], true);
            let messages = result["messages"].as_array().unwrap();
            assert_eq!(
                messages
                    .iter()
                    .map(|m| m["urn"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["old", "new"]
            );
            assert_eq!(messages[1]["from_me"], true);
        } else {
            assert!(
                result.is_err(),
                "conflicting {conflict} must not be reported complete"
            );
        }
    }
}

#[tokio::test]
async fn linkedin_backfill_indexing_is_bounded_and_cancellable() {
    for (budget, cancelled, expected_remaining) in
        [(0, false, 1001), (1, true, 1001), (1, false, 1)]
    {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(support::respond)
            .mount(&server)
            .await;
        let reader = augmentagent_channel_linkedin::archive::ArchiveReader::for_test(
            support::auth(),
            server.uri(),
        )
        .unwrap();
        let store = Store::open(":memory:").unwrap();
        // Deletions from unrelated channels also occupy this shared queue.
        store
            .with_conn(|c| {
                for i in 0..1001 {
                    c.execute(
                        "INSERT INTO message_index_queue(message_id) VALUES (?1)",
                        [format!("unrelated-deleted-{i}")],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let result = linkedin_archive::backfill_with_reader(
            &reader,
            &store,
            Some("PRIMARY_INBOX"),
            budget,
            false,
            false,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(result["complete"], false);
        let remaining: i64 = store
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM message_index_queue", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(
            remaining, expected_remaining,
            "budget={budget}, cancelled={cancelled}"
        );
        if budget == 0 || cancelled {
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }
}

// ---- #2503 thread links ---------------------------------------------------

const ME: &str = "urn:li:fsd_profile:ME";
const LINK: &str = "https://www.linkedin.com/messaging/thread/2-synthetic%3D%3D/?filter=unread";
const URN: &str = "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-synthetic==)";

fn archive() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store.with_conn(|c| {
        for (account, conversation, urn, name) in [
            (ME, URN, ME, "Owner"),
            (ME, URN, "urn:li:fsd_profile:PEER", "Synthetic Person"),
            (ME, "urn:li:msg_conversation:(urn:li:fsd_profile:ME,2-other)", "urn:li:fsd_profile:X", "Somebody Else"),
            ("urn:li:fsd_profile:OLD", "urn:li:msg_conversation:(urn:li:fsd_profile:OLD,2-synthetic==)", "urn:li:fsd_profile:Y", "Other Account"),
        ] {
            c.execute("INSERT INTO linkedin_archive_participants(account,conversation,urn,name,observed_at_ms) VALUES(?1,?2,?3,?4,1)",
                [account, conversation, urn, name])?;
        }
        Ok(())
    }).unwrap();
    (dir, store)
}

#[tokio::test]
async fn a_thread_link_is_read_by_its_conversation_urn() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(wiremock::ResponseTemplate::new(401)).mount(&server).await;
    let reader = augmentagent_channel_linkedin::archive::ArchiveReader::for_test(support::auth(), server.uri()).unwrap();
    let live = linkedin_archive::thread_output(&reader, LINK, None, 1, true).await;
    let asked = server.received_requests().await.unwrap()[0].url.to_string();
    let asked = asked.replace("%3A", ":").replace("%28", "(").replace("%2C", ",").replace("%3D", "=");
    assert!(asked.contains(&format!("urn:li:msg_conversation:({},2-synthetic==", reader.mailbox())), "{asked}");
    for other in ["https://example.test/messaging/thread/2-x/", "https://www.linkedin.com/in/person/"] {
        let error = linkedin_archive::thread_output(&reader, other, None, 1, true).await.unwrap_err().to_string();
        assert!(error.contains("not a LinkedIn messaging thread link"), "{error}");
    }

    // The refused session falls back to the names the archive already has.
    let (_dir, store) = archive();
    let out = linkedin_archive::thread_or_archive(&store, Some(ME), LINK, true, live).unwrap();
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((out["source"].as_str(), out["complete"].as_bool()), (Some("archive"), Some(false)));
    assert_eq!(out["conversation"]["urn"], URN);
    let people = out["conversation"]["participants"].as_array().unwrap();
    assert_eq!(people.len(), 2, "only this thread in this account: {people:?}");
    assert_eq!((people[1]["name"].as_str(), people[1]["profile_url"].as_str()),
        (Some("Synthetic Person"), Some("https://www.linkedin.com/in/PEER")));
}

#[test]
fn a_refused_session_says_to_reconnect_and_whether_the_archive_knows_the_thread() {
    use augmentagent_channel_linkedin::archive::ArchiveError;
    let (_dir, store) = archive();
    for refused in [ArchiveError::Auth, ArchiveError::Redirect] {
        let text = linkedin_archive::thread_or_archive(&store, Some(ME), URN, false, Err(refused.into())).unwrap();
        assert!(text.contains("linkedin login") && text.contains("Synthetic Person"), "{text}");
        assert!(!text.contains("Owner") && !text.contains("Somebody") && !text.contains("Other Account"), "{text}");
    }
    for unknown in ["https://www.linkedin.com/messaging/thread/2-unknown/", "https://www.linkedin.com/messaging/thread/synthetic==/"] {
        let error = linkedin_archive::thread_or_archive(&store, Some(ME), unknown, true, Err(ArchiveError::Redirect.into()))
            .unwrap_err().to_string();
        assert!(error.contains("linkedin login") && error.contains("does not have this thread"), "{error}");
    }
    // No saved session at all.
    let none = linkedin_archive::thread_or_archive(&store, None, LINK, false, Err(anyhow::anyhow!("no credentials"))).unwrap();
    assert!(none.contains("no credentials"), "{none}");
    // Anything else is not a session problem, and success is untouched.
    let error = linkedin_archive::thread_or_archive(&store, Some(ME), LINK, true, Err(ArchiveError::Timeout.into())).unwrap_err();
    assert_eq!(error.to_string(), ArchiveError::Timeout.to_string());
    assert_eq!(linkedin_archive::thread_or_archive(&store, Some(ME), LINK, true, Ok("live".into())).unwrap(), "live");
}
