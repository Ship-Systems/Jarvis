use anyhow::{bail, Result};
use augmentagent_channel_core::model_router;
use clap::Subcommand;

#[derive(Clone, Subcommand)]
pub enum Command {
    /// Print shell settings for an interactive gateway client.
    Env {
        #[arg(long, conflicts_with = "codex")]
        claude: bool,
        #[arg(long, conflicts_with = "claude")]
        codex: bool,
    },
}

pub fn run(command: Command) -> Result<()> {
    match command {
        Command::Env { claude, codex } => {
            if claude == codex {
                bail!("Specify exactly one of --claude or --codex");
            }
            let config = model_router::load()?
                .ok_or_else(|| anyhow::anyhow!("Model router configuration is required"))?;
            if claude {
                for (name, value) in config.claude_env() {
                    println!("export {name}={}", shell_quote(&value));
                }
                println!("unset ANTHROPIC_API_KEY");
                println!("unset CLAUDE_CODE_OAUTH_TOKEN");
            } else {
                println!("export AUGMENTAGENT_ROUTER_API_KEY={}", shell_quote(&config.api_key));
                println!("unset CODEX_API_KEY");
                print!("gateway_args=(");
                for override_value in config.codex_overrides() {
                    print!(" -c {}", shell_quote(&override_value));
                }
                println!(" )");
            }
            Ok(())
        }
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn shell_quote_preserves_special_characters() {
        assert_eq!(shell_quote("a'b $c"), "'a'\\''b $c'");
    }
}
