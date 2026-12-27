//! Owner messages sent while no process was connected to Discord.
//!
//! Discord does not deliver to a new gateway session what an earlier one
//! missed. So on every `Ready` (a daemon start, or a reconnect that could not
//! resume) the owner's conversations are read back over REST and each message
//! nobody took is handled as if it had just arrived. The receipt written when
//! a message is taken (`Store::discord_take_message`) makes that exactly once.
//!
//! Limits: at most [`MAX_AGE`] back, and only messages. A button clicked while
//! no process is connected cannot be recovered; Discord shows the click failed.
use std::time::Duration;

use serenity::all::{Channel, ChannelId, GetMessages, GuildId, Http, Message, MessageId, UserId};

/// How far back a start looks. Long enough for any restart or a short outage;
/// answering much older questions unprompted would surprise more than help.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(60 * 60);
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;
const PAGE: u8 = 100;

/// The smallest message ID created at `ms`.
pub(crate) fn snowflake_at(ms: i64) -> u64 {
    ((ms - DISCORD_EPOCH_MS).max(0) as u64) << 22
}

async fn read_since(http: &Http, channel: ChannelId, since: u64) -> Result<Vec<Message>, serenity::Error> {
    let mut found: Vec<Message> = Vec::new();
    let mut after = since.max(1);
    loop {
        let page = channel.messages(http, GetMessages::new().after(MessageId::new(after)).limit(PAGE)).await?;
        let full = page.len() == usize::from(PAGE);
        after = page.iter().map(|m| m.id.get()).max().unwrap_or(after);
        found.extend(page);
        if !full {
            return Ok(found);
        }
    }
}

/// The messages since `since_ms` in the owner's conversations (`channels`,
/// their active threads and the DM) that are not `taken`, oldest first. Whether
/// each is a request is for the ordinary message handler to decide; only the
/// owner's and webhook-relayed ones can be.
pub(crate) async fn missed_messages(
    http: &Http,
    owner: UserId,
    channels: &[ChannelId],
    since_ms: i64,
    taken: impl Fn(u64) -> bool,
) -> Result<Vec<Message>, serenity::Error> {
    let since = snowflake_at(since_ms);
    let mut sources: Vec<(ChannelId, Option<GuildId>)> = Vec::new();
    let mut guilds: Vec<GuildId> = Vec::new();
    for channel in channels {
        if let Channel::Guild(found) = channel.to_channel(http).await? {
            sources.push((*channel, Some(found.guild_id)));
            if !guilds.contains(&found.guild_id) {
                guilds.push(found.guild_id);
            }
        }
    }
    for guild in guilds {
        for thread in guild.get_active_threads(http).await?.threads {
            if thread.parent_id.is_some_and(|parent| channels.contains(&parent)) {
                sources.push((thread.id, Some(guild)));
            }
        }
    }
    // An owner who does not accept DMs from the bot has none to miss.
    match owner.create_dm_channel(http).await {
        Ok(dm) => sources.push((dm.id, None)),
        Err(error) => tracing::debug!("no owner DM to catch up: {error}"),
    }

    let mut missed = Vec::new();
    for (channel, guild) in sources {
        for mut message in read_since(http, channel, since).await? {
            let from_owner = message.author.id == owner || message.webhook_id.is_some();
            if from_owner && !taken(message.id.get()) {
                // REST omits the guild; without it a channel message reads as a DM.
                message.guild_id = guild;
                missed.push(message);
            }
        }
    }
    missed.sort_by_key(|message| message.id);
    missed.dedup_by_key(|message| message.id);
    Ok(missed)
}

#[cfg(test)]
#[path = "catch_up_tests.rs"]
mod tests;
