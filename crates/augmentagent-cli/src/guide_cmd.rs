//! #2302 — `augmentagent guide [<topic>]` prints an embedded command manual
//! (`augmentagent_channel_core::guides`). Read-only and needs no database, so
//! the query agent can run it before its first use of a command.

use augmentagent_channel_core::guides;

/// The text `augmentagent guide [<topic>]` prints: the topic's manual, or the
/// topic list when no topic is given. An unknown topic is an error that lists
/// the real ones, so the agent can correct itself in one more call.
pub fn render(topic: Option<&str>) -> anyhow::Result<String> {
    match topic {
        None => Ok(guides::listing()),
        Some(topic) => guides::find(topic).map(|guide| guide.body.to_string()).ok_or_else(|| {
            anyhow::anyhow!("no guide named {topic:?}\n\n{}", guides::listing())
        }),
    }
}

/// The manual a per-command alias (`gmail guide`, `calendar guide`, …) prints.
pub fn alias(topic: &str) -> &'static str {
    guides::find(topic).unwrap_or_else(|| panic!("guide alias names a missing topic {topic}")).body
}

pub fn run(topic: Option<&str>) -> anyhow::Result<()> {
    print!("{}", render(topic)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn guide_parses_with_and_without_a_topic() {
        let cli = crate::Cli::try_parse_from(["augmentagent", "guide", "email"]).unwrap();
        assert!(matches!(cli.cmd, crate::Cmd::Guide { topic: Some(ref t) } if t == "email"));
        let cli = crate::Cli::try_parse_from(["augmentagent", "guide"]).unwrap();
        assert!(matches!(cli.cmd, crate::Cmd::Guide { topic: None }));
    }

    #[test]
    fn a_topic_prints_its_whole_manual() {
        for guide in guides::GUIDES {
            assert_eq!(render(Some(guide.topic)).unwrap(), guide.body);
        }
        assert!(render(Some("email")).unwrap().contains("--reply-to-message-id"));
    }

    #[test]
    fn no_topic_lists_every_topic() {
        let listing = render(None).unwrap();
        for guide in guides::GUIDES {
            assert!(listing.contains(&format!("- {}: ", guide.topic)), "listing misses {}", guide.topic);
        }
    }

    #[test]
    fn an_unknown_topic_fails_and_names_the_real_ones() {
        let error = render(Some("gmail-manual")).unwrap_err().to_string();
        assert!(error.contains("no guide named \"gmail-manual\""));
        assert!(error.contains("- email: "));
    }

    /// The older per-command guides print the same manuals, so an agent that
    /// runs `gmail guide` gets the full text rather than a summary.
    #[test]
    fn per_command_aliases_print_the_full_manuals() {
        assert_eq!(alias("email"), render(Some("email")).unwrap());
        for (args, topic) in [(["augmentagent", "gmail", "guide"], "email"), (["augmentagent", "calendar", "guide"], "calendar"),
                              (["augmentagent", "gdrive", "guide"], "gdrive"), (["augmentagent", "messages", "guide"], "recall")] {
            assert!(crate::Cli::try_parse_from(args).is_ok(), "{args:?} no longer parses");
            assert!(alias(topic).len() > 1000);
        }
    }
}
