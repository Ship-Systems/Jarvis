//! Button clicks and slash commands across a daemon restart.
//!
//! Discord delivers a click only to the gateway sessions connected at that
//! moment, and shows "This interaction failed" when nobody answers within 3 s.
//! A restart leaves about a second with no session. So a stopping daemon first
//! starts a relay: a separate small process on its own gateway session that
//! writes each click down and never acts on one. The next daemon answers the
//! ones nobody took as soon as it is connected, normally well inside the 3 s,
//! and the relay ends. If that daemon is slow, the relay tells Discord that the
//! answer is coming, which gives the daemon minutes instead of seconds. The receipt every handler takes first
//! (`Store::discord_take_message`) keeps a click from being handled twice,
//! however many sessions saw it.
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use augmentagent_store::Store;
use serenity::all::{
    Builder, Context, CreateInteractionResponse, CreateInteractionResponseMessage, Event, GatewayIntents, Http, Interaction,
};
use serenity::client::RawEventHandler;
use tracing::{info, warn};

/// Discord's limit for the first answer to a click, with room for the call.
pub(crate) const ANSWER_WITHIN: Duration = Duration::from_millis(2_800);
/// When the relay acknowledges a click that nobody has taken.
const ACKNOWLEDGE_AFTER: Duration = Duration::from_millis(2_000);
/// How long a new daemon looks for recorded clicks once it is connected.
pub(crate) const LOOK_FOR: Duration = Duration::from_secs(6);
/// The relay's own limit, should no daemon come back.
const LIFETIME: Duration = Duration::from_secs(300);
/// How long the relay stays after the new daemon connected.
const OVERLAP: Duration = Duration::from_secs(5);
/// How long a stop waits for the relay to connect.
const CONNECT_WITHIN: Duration = Duration::from_secs(12);
/// Discord lets one session of a bot identify every 5 s. The next daemon must
/// not be the one that waits.
const IDENTIFY_SPACING: Duration = Duration::from_millis(5_500);
/// The most a stop spends on [`start`].
pub const START_BUDGET: Duration = Duration::from_secs(18);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct Recorder {
    store: Arc<Store>,
}

#[serenity::async_trait]
impl RawEventHandler for Recorder {
    async fn raw_event(&self, ctx: Context, event: Event) {
        match event {
            Event::Ready(_) => {
                info!("click relay connected");
                if let Err(error) = self.store.discord_gateway_ready("relay", now_ms()) {
                    warn!("click relay could not report ready: {error}");
                }
            }
            // Events run on tasks of their own, so waiting here delays no other.
            Event::InteractionCreate(event) => {
                record(&self.store, &event.interaction);
                tokio::time::sleep(ACKNOWLEDGE_AFTER).await;
                acknowledge_if_untaken(&ctx.http, &self.store, &event.interaction).await;
            }
            _ => {}
        }
    }
}

fn record(store: &Store, interaction: &Interaction) {
    // Serenity needs `type` to read an interaction and leaves it out when
    // writing one.
    let saved = serde_json::to_value(interaction)
        .map_err(|error| error.to_string())
        .and_then(|mut payload| {
            payload["type"] = u8::from(interaction.kind()).into();
            let payload = payload.to_string();
            store.discord_record_click(interaction.id().get(), &payload, now_ms()).map_err(|error| error.to_string())
        });
    if let Err(error) = saved {
        warn!("click relay could not record a click: {error}");
    }
}

/// Tell Discord the answer is coming, unless a daemon is already on it.
async fn acknowledge_if_untaken(http: &Http, store: &Store, click: &Interaction) {
    let id = click.id();
    // An unreadable receipt counts as taken: a daemon's own answer comes first.
    if store.discord_message_taken(id.get()).unwrap_or(true) {
        return;
    }
    let token = match click {
        Interaction::Command(click) => &click.token,
        Interaction::Component(click) => &click.token,
        Interaction::Modal(click) => &click.token,
        _ => return,
    };
    let wait = CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new().ephemeral(true));
    match wait.execute(http, (id, token.as_str())).await {
        Ok(()) => {
            info!(interaction_id = %id, "the next daemon is slow: click acknowledged");
            if let Err(error) = store.discord_click_acknowledged(id.get()) {
                warn!("click relay could not note an acknowledged click: {error}");
            }
        }
        // Usually a daemon that answered in the same moment.
        Err(error) => info!(interaction_id = %id, "click not acknowledged: {error}"),
    }
}

/// The relay process: record clicks until the next daemon is connected.
pub async fn run(token: &str, store: Arc<Store>) -> Result<(), serenity::Error> {
    let started = now_ms();
    // Clicks need no intent, so the relay receives nothing else.
    let mut client = serenity::Client::builder(token, GatewayIntents::empty())
        .raw_event_handler(Recorder { store: Arc::clone(&store) })
        .await?;
    let until_replaced = async {
        let deadline = tokio::time::Instant::now() + LIFETIME;
        while tokio::time::Instant::now() < deadline {
            if store.discord_gateway_ready_since("daemon", started).unwrap_or(false) {
                tokio::time::sleep(OVERLAP).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::select! {
        ended = client.start() => ended,
        _ = until_replaced => Ok(()),
    }
}

/// The command that starts the relay so that it outlives this process. Under
/// systemd everything in the daemon's unit is killed with it, so the relay
/// gets a unit of its own. The token is passed by name, never as an argument.
fn command(under_systemd: bool, unit: &str, exe: &Path, db: &Path, cwd: &Path) -> (OsString, Vec<OsString>) {
    let mut run: Vec<OsString> =
        vec![exe.into(), "--db".into(), db.into(), "discord-click-relay".into()];
    if !under_systemd {
        return (run.remove(0), run);
    }
    let mut args: Vec<OsString> = ["--user", "--quiet", "--collect", "--setenv=DISCORD_BOT_TOKEN"].map(OsString::from).into();
    args.push(format!("--unit={unit}").into());
    let mut dir = OsString::from("--working-directory=");
    dir.push(cwd);
    args.push(dir);
    args.push("--".into());
    args.extend(run);
    ("systemd-run".into(), args)
}

/// Start the relay and return once it is connected and the next daemon may
/// identify at once. `false` when it could not: the restart goes on without.
pub async fn start(store: &Store, exe: &Path, db: &Path, cwd: &Path) -> bool {
    let started = now_ms();
    let (program, args) = command(
        std::env::var_os("INVOCATION_ID").is_some(),
        &format!("jarvis-click-relay-{started}"),
        exe,
        db,
        cwd,
    );
    let mut command = tokio::process::Command::new(program);
    command.args(args).current_dir(cwd)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    let _relay = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            warn!("click relay did not start: {error}");
            return false;
        }
    };
    let deadline = tokio::time::Instant::now() + CONNECT_WITHIN;
    while !store.discord_gateway_ready_since("relay", started).unwrap_or(false) {
        if tokio::time::Instant::now() >= deadline {
            warn!("click relay did not connect in time; a button clicked during this restart may fail");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(IDENTIFY_SPACING).await;
    true
}

/// The clicks nobody has answered that Discord still accepts an answer to.
pub(crate) fn untaken(store: &Store) -> Vec<Interaction> {
    let since = now_ms() - ANSWER_WITHIN.as_millis() as i64;
    match store.discord_untaken_clicks(since) {
        Ok(clicks) => clicks
            .iter()
            .filter_map(|payload| match serde_json::from_str(payload) {
                Ok(click) => Some(click),
                Err(error) => {
                    warn!("a recorded click is unreadable: {error}");
                    None
                }
            })
            .collect(),
        Err(error) => {
            warn!("cannot look for recorded clicks: {error}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Arc<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path().join("data.db")).unwrap());
        (dir, store)
    }

    fn message() -> serde_json::Value {
        let mut message = serenity::all::Message::default();
        message.id = 444.into();
        message.channel_id = 222.into();
        serde_json::to_value(message).unwrap()
    }

    fn user() -> serde_json::Value {
        serde_json::json!({"id":"7","username":"owner","discriminator":"0","avatar":null})
    }

    /// The next daemon must see exactly what the relay saw, for each kind of
    /// click the bot handles.
    #[test]
    fn a_recorded_click_comes_back_whole_and_only_once() {
        let (_dir, store) = store();
        let base = |id: &str, kind: u8, data: serde_json::Value| serde_json::json!({
            "id":id, "application_id":"333", "type":kind, "channel_id":"222", "data":data, "user":user(),
            "token":"fixture-token", "version":1, "message":message(), "locale":"en-US",
            "entitlements":[], "attachment_size_limit":10485760, "authorizing_integration_owners":{}});
        // A click in a server carries the member instead of the user.
        let in_server = |mut click: serde_json::Value| {
            click["guild_id"] = "9".into();
            click["member"] = serde_json::json!({"user":user(),"roles":[],"joined_at":null,"premium_since":null,
                "deaf":false,"mute":false,"nick":null,"avatar":null,"flags":0,"pending":false,"permissions":"8"});
            click.as_object_mut().unwrap().remove("user");
            click
        };
        let clicks = [
            in_server(base("1001", 3, serde_json::json!({"custom_id":"aa:approve:x","component_type":2}))),
            base("1002", 5, serde_json::json!({"custom_id":"aa:revise:x","components":[{"type":1,"components":[
                {"type":4,"custom_id":"note","value":"shorter"}]}]})),
            in_server(base("1003", 2, serde_json::json!({"id":"5","name":"crm","type":1,
                "options":[{"name":"who","type":1,"options":[{"name":"name","type":3,"value":"Alex"}]}]}))),
            in_server(base("1004", 3, serde_json::json!({"custom_id":"aa:quick:x","component_type":3,"values":["shorter"]}))),
        ];
        for click in clicks {
            record(&store, &serde_json::from_value(click).unwrap());
        }
        for payload in store.discord_untaken_clicks(0).unwrap() {
            serde_json::from_str::<Interaction>(&payload).unwrap_or_else(|error| panic!("{error}: {payload}"));
        }
        let found = untaken(&store);
        assert_eq!(found.iter().map(|click| click.id().get()).collect::<Vec<_>>(), [1001, 1002, 1003, 1004]);
        let Interaction::Component(button) = &found[0] else { panic!("{:?}", found[0]) };
        assert_eq!((button.data.custom_id.as_str(), button.token.as_str(), button.user.id.get(), button.message.id.get()),
            ("aa:approve:x", "fixture-token", 7, 444));
        let Interaction::Modal(modal) = &found[1] else { panic!("{:?}", found[1]) };
        assert!(serde_json::to_string(&modal.data).unwrap().contains("shorter"));
        assert_eq!(button.guild_id.map(|guild| guild.get()), Some(9));
        let Interaction::Command(command) = &found[2] else { panic!("{:?}", found[2]) };
        assert_eq!(command.data.name, "crm");
        assert!(format!("{:?}", command.data.options()).contains("Alex"));
        let Interaction::Component(select) = &found[3] else { panic!("{:?}", found[3]) };
        assert!(format!("{:?}", select.data.kind).contains("shorter"));

        assert!(store.discord_take_message(1001, 222, now_ms()).unwrap());
        assert_eq!(untaken(&store).len(), 3);
    }

    fn click() -> Interaction {
        serde_json::from_value(serde_json::json!({
            "id":"1001", "application_id":"333", "type":3, "channel_id":"222", "user":user(),
            "data":{"custom_id":"aa:approve:x","component_type":2}, "token":"fixture-token", "version":1,
            "message":message(), "locale":"en-US", "entitlements":[], "attachment_size_limit":10485760,
            "authorizing_integration_owners":{}}))
        .unwrap()
    }

    fn http(server: &mockito::Server) -> serenity::all::Http {
        serenity::all::HttpBuilder::new("test-token").proxy(server.url()).ratelimiter_disabled(true).build()
    }

    /// The next daemon is slow: the relay buys time without acting on the click.
    #[tokio::test]
    async fn a_click_nobody_took_is_acknowledged_and_stays_on_offer() {
        let (_dir, store) = store();
        let mut server = mockito::Server::new_async().await;
        let ack = server.mock("POST", mockito::Matcher::Regex("/interactions/1001/fixture-token/callback".into()))
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({"type":5,"data":{"flags":64}})))
            .with_status(204).expect(1).create_async().await;
        record(&store, &click());
        acknowledge_if_untaken(&http(&server), &store, &click()).await;
        ack.assert_async().await;
        assert_eq!(store.discord_untaken_clicks(now_ms() + 60_000).unwrap().len(), 1);
        assert!(!store.discord_message_taken(1001).unwrap(), "the relay never takes a click");
    }

    #[tokio::test]
    async fn a_click_a_daemon_took_is_left_alone() {
        let (_dir, store) = store();
        let mut server = mockito::Server::new_async().await;
        let ack = server.mock("POST", mockito::Matcher::Any).expect(0).create_async().await;
        record(&store, &click());
        store.discord_take_message(1001, 0, now_ms()).unwrap();
        acknowledge_if_untaken(&http(&server), &store, &click()).await;
        ack.assert_async().await;
    }

    /// The acknowledgement has to arrive inside Discord's 3 s.
    #[test]
    fn the_relay_acknowledges_with_time_to_spare() {
        assert!(ACKNOWLEDGE_AFTER + Duration::from_millis(700) <= Duration::from_secs(3));
    }

    #[test]
    fn under_systemd_the_relay_gets_its_own_unit_and_the_token_stays_out_of_the_arguments() {
        let at = Path::new;
        let (program, args) = command(true, "jarvis-click-relay-1", at("/a/augmentagent"), at("/a/data.db"), at("/a"));
        assert_eq!(program, "systemd-run");
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(args, ["--user", "--quiet", "--collect", "--setenv=DISCORD_BOT_TOKEN", "--unit=jarvis-click-relay-1",
            "--working-directory=/a", "--", "/a/augmentagent", "--db", "/a/data.db", "discord-click-relay"]);
        let (program, args) = command(false, "u", at("/a/augmentagent"), at("/a/data.db"), at("/a"));
        assert_eq!((program.to_str().unwrap(), args.len()), ("/a/augmentagent", 3));
    }

    /// A relay that never connects must not hold a deploy.
    #[tokio::test(start_paused = true)]
    async fn a_relay_that_does_not_connect_only_costs_its_budget() {
        let (dir, store) = store();
        let start_at = tokio::time::Instant::now();
        assert!(!start(&store, Path::new("/usr/bin/true"), &dir.path().join("data.db"), dir.path()).await);
        assert!(start_at.elapsed() < START_BUDGET);
        assert!(CONNECT_WITHIN + IDENTIFY_SPACING < START_BUDGET);
    }
}
