//! MCP tools that let the agent ask for a bank link (#2415). They only file and
//! read a request in the local database. The link is made by the daemon and
//! goes to the owner's DM; this process has no bank credentials to make one.

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result};
use augmentagent_approval_discord::AuditCtx;
use augmentagent_channel_core::reasoner::ReasonerOpts;
use augmentagent_finance::FinanceStore;
use serde_json::{json, Value};

const DB_ENV: &str = "AUGMENTAGENT_DB";

/// Only a Discord turn: the link is delivered there.
fn from_discord(ctx: &AuditCtx) -> bool {
    let elsewhere = augmentagent_phone::context::current()
        .is_some_and(|turn| turn.origin.conversation.account().platform().as_str() != "discord");
    ctx.http.is_some() && ctx.channel_id.is_some() && !elsewhere
}

/// Without bank credentials in the daemon no link could ever be made, so the
/// agent is not offered the tools.
pub fn configure(opts: &mut ReasonerOpts, ctx: &AuditCtx, bin: &Path, db: Option<&Path>) -> Result<()> {
    let set = |name: &str| std::env::var(name).is_ok_and(|value| !value.is_empty());
    match crate::finance::environment() {
        Ok(environment) if set("PLAID_CLIENT_ID") && set("PLAID_SECRET") => attach(opts, ctx, bin, db, &environment),
        _ => Ok(()),
    }
}

fn attach(opts: &mut ReasonerOpts, ctx: &AuditCtx, bin: &Path, db: Option<&Path>, environment: &str) -> Result<()> {
    let (true, true, Some(db)) = (ctx.owner_authorized, from_discord(ctx), db) else {
        return Ok(());
    };
    let mut settings: Value = opts
        .settings_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_else(|| json!({}));
    let db = if db.is_absolute() { db.to_path_buf() } else { std::env::current_dir()?.join(db) };
    settings["mcpServers"]["finance_link"] = json!({
        "command": bin,
        "args": ["finance-link-tool", "--environment", environment],
        "timeout": 30,
        "env": {DB_ENV: db.display().to_string()},
    });
    opts.settings_json = Some(settings.to_string());
    for tool in ["request_link", "link_status"] {
        opts.allowed_tools.push(format!("mcp__finance_link__{tool}"));
    }
    opts.system_prompt.push_str("\nBank links: when the owner asks to connect a bank account, call mcp__finance_link__request_link. The daemon sends the link to the owner's Discord DM; you never see it, so do not ask for it, repeat it or make one up. Say it is on its way and use link_status with the request_id if asked. Set statements only when the owner asks for statements: that needs their approval on a card first.\n");
    Ok(())
}

fn call(db: &Path, environment: &str, name: &str, args: &Value) -> Result<Value> {
    let object = args.as_object().context("arguments must be an object")?;
    let known = |allowed: &[&str]| object.keys().all(|key| allowed.contains(&key.as_str()));
    let mut store = FinanceStore::open(db)?;
    match name {
        "request_link" => {
            anyhow::ensure!(known(&["alias", "statements", "update_item"]), "unexpected argument");
            let alias = args["alias"].as_str().context("alias is required")?;
            let statements = match object.get("statements") {
                None => false,
                Some(value) => value.as_bool().context("statements must be true or false")?,
            };
            let update_item = match object.get("update_item") {
                None => None,
                Some(value) => Some(value.as_str().context("update_item must be a string")?),
            };
            match store.request_link(environment, alias, statements, update_item, chrono::Utc::now())? {
                Ok(request) => Ok(json!({"request_id":request.id,"delivery":"owner_dm"})),
                Err(refusal) => anyhow::bail!(refusal.0),
            }
        }
        "link_status" => {
            anyhow::ensure!(known(&["request_id"]), "unexpected argument");
            let id = args["request_id"].as_str().context("request_id is required")?;
            store.link_status(environment, id)?.context("unknown_request")
        }
        _ => anyhow::bail!("unknown tool"),
    }
}

fn dispatch(db: &Path, environment: &str, req: &Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let result = match req["method"].as_str().unwrap_or("") {
        "initialize" => json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},
            "serverInfo":{"name":"augmentagent-finance-link","version":"1.0"}}),
        "ping" => json!({}),
        "tools/list" => json!({"tools":[
            {"name":"request_link","description":"Ask for a secure bank-connection link. It is sent to the owner's Discord DM and never returned here. One open link at a time, three requests a day.",
             "inputSchema":{"type":"object","properties":{
                "alias":{"type":"string","description":"What the owner calls this bank or account."},
                "statements":{"type":"boolean","description":"Also fetch statements. The owner must approve a card first."},
                "update_item":{"type":"string","description":"item_id from `finance status`, to reconnect an existing bank."}},
                "required":["alias"],"additionalProperties":false}},
            {"name":"link_status","description":"Where a request stands: approval_required, pending, delivered, importing, imported, expired, declined or failed.",
             "inputSchema":{"type":"object","properties":{"request_id":{"type":"string"}},"required":["request_id"],"additionalProperties":false}}
        ]}),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or_default();
            match call(db, environment, name, &req["params"]["arguments"]) {
                Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                Err(error) => json!({"isError":true,"content":[{"type":"text","text":error.to_string()}]}),
            }
        }
        _ => return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub fn serve(environment: &str) -> Result<()> {
    let db = std::env::var(DB_ENV).with_context(|| format!("{DB_ENV} is required"))?;
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let reply = match serde_json::from_str::<Value>(&line?) {
            Ok(request) if request.get("id").is_none() => continue,
            Ok(request) => dispatch(Path::new(&db), environment, &request),
            Err(_) => json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(ctx: &AuditCtx) -> Option<Value> {
        let mut opts = augmentagent_channel_core::reasoner::ask_opts("wiki".into(), "repo".into());
        attach(&mut opts, ctx, Path::new("/fixture/augmentagent"), Some(Path::new("/fixture/owner.db")), "sandbox").unwrap();
        let settings: Value = opts.settings_json.as_deref().map(|s| serde_json::from_str(s).unwrap()).unwrap_or_default();
        let server = settings["mcpServers"].get("finance_link").cloned();
        assert_eq!(opts.allowed_tools.iter().any(|t| t.contains("finance_link")), server.is_some());
        server
    }

    fn discord_owner() -> AuditCtx {
        AuditCtx {
            http: Some(std::sync::Arc::new(serenity::http::Http::new(""))),
            channel_id: Some(serenity::all::ChannelId::new(1)),
            owner_authorized: true,
            ..AuditCtx::empty()
        }
    }

    #[test]
    fn not_registered_without_owner_authorized() {
        assert!(configured(&AuditCtx { owner_authorized: false, ..discord_owner() }).is_none());
    }

    #[test]
    fn not_registered_for_non_discord_turn() {
        assert!(configured(&AuditCtx { http: None, ..discord_owner() }).is_none());
        assert!(configured(&AuditCtx { owner_authorized: true, ..AuditCtx::empty() }).is_none());
    }

    #[test]
    fn subprocess_env_has_no_plaid_vars() {
        let server = configured(&discord_owner()).unwrap();
        assert_eq!(server["env"], json!({"AUGMENTAGENT_DB":"/fixture/owner.db"}));
        assert!(!server.to_string().contains("PLAID"));
    }

    fn ask(db: &Path, name: &str, args: Value) -> (bool, String) {
        let reply = dispatch(db, "sandbox", &json!({"id":1,"method":"tools/call","params":{"name":name,"arguments":args}}));
        let text = reply["result"]["content"][0]["text"].as_str().unwrap().to_string();
        (reply["result"]["isError"] != true, text)
    }

    #[test]
    fn request_link_output_never_contains_url_or_link_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let (ok, text) = ask(&db, "request_link", json!({"alias":"Household"}));
        assert!(ok, "{text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply.as_object().unwrap().keys().collect::<Vec<_>>(), ["delivery", "request_id"]);
        assert_eq!(reply["delivery"], "owner_dm");
        let (ok, status) = ask(&db, "link_status", json!({"request_id":reply["request_id"]}));
        assert!(ok);
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!((&status["status"], &status["error"]), (&json!("pending"), &Value::Null));
        // A second one is refused while the first is open.
        assert_eq!(ask(&db, "request_link", json!({"alias":"Other"})), (false, "link_already_open".into()));
        assert_eq!(ask(&db, "link_status", json!({"request_id":"nope"})), (false, "unknown_request".into()));
    }

    #[test]
    fn rejects_unknown_update_item_and_malformed_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        for args in [
            json!({"alias":"Bank","update_item":"missing"}), json!({}), json!({"alias":""}), json!({"alias":"Bank","statements":"yes"}),
            json!({"alias":"Bank","update_item":7}), json!({"alias":"Bank","url":"x"}), json!(null),
        ] {
            assert!(!ask(&db, "request_link", args.clone()).0, "{args}");
        }
        assert!(ask(&db, "request_link", json!({"alias":"Bank","statements":true})).0, "nothing refused was stored");
    }
}
