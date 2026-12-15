//! Reply drafting with research tools, run as bridged Claude (#3491, spec
//! `docs/specs/owner-full-mode.md` D5).
//!
//! A drafting call starts from a stranger's message with nobody watching, so
//! every tool it may use runs through Jarvis's tool bridge: the wiki is read
//! only, the shared read-only lookups (without the owner's finance) are the
//! only integration commands, programs run in the bridge sandbox with no
//! network, and Write and Edit reach only a fresh per-call workspace. Native
//! web search and fetch, and the read-only memory server, sit beside the
//! bridge. There is no send path and no host shell, so an approval card stays
//! the only way a reply goes out.
use crate::reasoner::{Reasoner, ReasonerOpts};
use std::path::{Path, PathBuf};

/// Where per-call drafting workspaces live, under the state directory.
pub const WORKSPACES_DIR: &str = "draft-workspaces";

/// One drafting call's workspace: created owner-only, removed however the
/// call ends (the guard drops on success, error, timeout and cancel).
pub struct DraftWorkspace {
    path: PathBuf,
}

impl DraftWorkspace {
    pub fn create_in(state_dir: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let root = state_dir.join(WORKSPACES_DIR);
        std::fs::create_dir_all(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let path = root.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DraftWorkspace {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            tracing::warn!(path = %self.path.display(), "draft workspace cleanup failed: {error}");
        }
    }
}

/// Remove workspaces a crash left behind. Called once at daemon start.
pub fn sweep(state_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(state_dir.join(WORKSPACES_DIR)) else { return };
    for entry in entries.flatten() {
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(path = %entry.path().display(), "stale draft workspace not removed: {error}");
        }
    }
}

/// The bridged-Claude drafting preset.
pub fn draft_research_opts(
    system_prompt: String,
    wiki_root: PathBuf,
    repo_root: PathBuf,
    workspace: PathBuf,
    source: &str,
) -> ReasonerOpts {
    let wiki_root = std::fs::canonicalize(&wiki_root).unwrap_or(wiki_root);
    let workspace = std::fs::canonicalize(&workspace).unwrap_or(workspace);
    let db_path = crate::reasoner::resolve_db_path(&repo_root);
    let binary = repo_root.join("target/release/augmentagent");
    let settings_json = serde_json::json!({
        "mcpServers": {
            "memory": {
                "command": repo_root.join("target/release/augmentagent-mcp-memory").to_string_lossy(),
                "args": [],
                "env": { "AUGMENTAGENT_DB": db_path.to_string_lossy() }
            }
        }
    })
    .to_string();
    let mut env: Vec<(String, String)> = vec![
        ("AUGMENTAGENT_DB".into(), db_path.to_string_lossy().into_owned()),
        ("WIKI_ROOT".into(), wiki_root.to_string_lossy().into_owned()),
        ("AUGMENTAGENT_REPO_ROOT".into(), repo_root.to_string_lossy().into_owned()),
        (crate::codex_tools::CLAUDE_BRIDGE_ENV.into(), "1".into()),
    ];
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        env.push(("XDG_CONFIG_HOME".into(), config_home.to_string_lossy().into_owned()));
    }
    if let Some(parent) = binary.parent() {
        let scripts = repo_root.join("scripts");
        let existing = std::env::var("PATH").unwrap_or_default();
        let joined = if existing.is_empty() {
            format!("{}:{}", parent.display(), scripts.display())
        } else {
            format!("{}:{}:{existing}", parent.display(), scripts.display())
        };
        env.push(("PATH".into(), joined));
    }
    // The granted Gmail lookups read it.
    if let Some(key) = crate::secret_loader::load_provider_key("COMPOSIO_API_KEY") {
        env.push(("COMPOSIO_API_KEY".into(), key));
    }
    let mut allowed_tools: Vec<String> = ["Read", "Grep", "Glob", "Write", "Edit"]
        .into_iter()
        .map(String::from)
        .collect();
    allowed_tools.extend(crate::readonly_lookups::MEMORY_TOOLS.into_iter().map(String::from));
    allowed_tools.extend(crate::readonly_lookups::command_tools(
        &repo_root,
        crate::readonly_lookups::LookupScope::Common,
    ));
    if crate::yolo_preset::SHELL_AVAILABLE {
        allowed_tools.extend(crate::yolo_preset::shell_tools());
        env.push((crate::codex_tools::WORKSPACE_SHELL_ENV.into(), "1".into()));
    }
    allowed_tools.extend(["WebSearch".to_string(), "WebFetch".to_string()]);
    let mut opts = crate::reasoner::draft_opts(system_prompt, Some(wiki_root.clone()));
    opts.allowed_tools = allowed_tools;
    opts.add_dirs = vec![wiki_root];
    opts.cwd = Some(workspace);
    opts.env = env;
    opts.settings_json = Some(settings_json);
    opts.restrict_env = true;
    // The audit id names the inbound message, so the "Drafting fetches"
    // view can show which message led to a fetch (spec R2).
    opts.session_id = Some(format!("draft_research:{source}"));
    opts
}

/// Draft a reply with research tools, falling back to today's `draft_opts`
/// when research is not possible here or the research call fails. Drafting
/// has no side effects outside its workspace, so a retry is safe.
pub async fn research_draft(
    reasoner: &dyn Reasoner,
    system_prompt: String,
    wiki_root: Option<PathBuf>,
    source: &str,
    prompt: &str,
) -> anyhow::Result<String> {
    let classic = |system_prompt: String, wiki_root: Option<PathBuf>| async move {
        reasoner
            .call(&crate::reasoner::draft_opts(system_prompt, wiki_root), prompt)
            .await
    };
    let (Some(wiki), Some(state)) = (wiki_root.clone(), crate::state_dir::state_dir()) else {
        return classic(system_prompt, wiki_root).await;
    };
    if !crate::yolo_preset::SHELL_AVAILABLE {
        return classic(system_prompt, wiki_root).await;
    }
    let workspace = match DraftWorkspace::create_in(&state) {
        Ok(workspace) => workspace,
        Err(error) => {
            tracing::warn!("research drafting unavailable, no workspace: {error}");
            return classic(system_prompt, wiki_root).await;
        }
    };
    let repo_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let opts = draft_research_opts(
        system_prompt.clone(),
        wiki,
        repo_root,
        workspace.path().to_path_buf(),
        source,
    );
    // Claude only: the bridge serves its tools; another provider would not
    // keep the same boundary. A latched Claude fails fast and falls back.
    let researched = crate::model_selection::SELECTED_PROFILE
        .scope(Some(crate::providers::ProviderKind::Claude), reasoner.call(&opts, prompt))
        .await;
    drop(workspace);
    match researched {
        Ok(answer) if !answer.trim().is_empty() => Ok(answer),
        Ok(_) => classic(system_prompt, wiki_root).await,
        Err(error) => {
            tracing::warn!(source, "research drafting failed, using the classic draft: {error:#}");
            classic(system_prompt, wiki_root).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{classify, CapabilityClass};
    use std::sync::{Arc, Mutex};

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let wiki = dir.path().join("wiki");
        let repo = dir.path().join("repo");
        let workspace = dir.path().join("state/draft-workspaces/w1");
        for path in [&wiki, &repo, &workspace] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(repo.join("data.db"), b"").unwrap();
        (dir, wiki, repo, workspace)
    }

    fn research(wiki: &Path, repo: &Path, workspace: &Path) -> ReasonerOpts {
        draft_research_opts("Draft a reply.".into(), wiki.into(), repo.into(), workspace.into(), "email:m-1")
    }

    #[test]
    fn the_tool_set_is_exactly_reads_lookups_workspace_and_web() {
        let (_dir, wiki, repo, workspace) = fixture();
        let opts = research(&wiki, &repo, &workspace);
        let tools = &opts.allowed_tools;
        for required in ["Read", "Grep", "Glob", "Write", "Edit", "WebSearch", "WebFetch"] {
            assert!(tools.iter().any(|t| t == required), "missing {required}: {tools:?}");
        }
        for memory in crate::readonly_lookups::MEMORY_TOOLS {
            assert!(tools.iter().any(|t| t == memory), "missing {memory}");
        }
        for lookup in crate::readonly_lookups::command_tools(&repo, crate::readonly_lookups::LookupScope::Common) {
            assert!(tools.contains(&lookup), "missing {lookup}");
        }
        assert!(!tools.iter().any(|t| t.contains("finance")), "no owner finance in drafting");
        assert!(!tools.iter().any(|t| t == "Bash" || t == "Skill" || t == "NotebookEdit"), "{tools:?}");
        for forbidden in ["send", "compose", " dm", "comment", "create", "rsvp", "reschedule", "sign",
                          "upload", "loop", "set-text", "approvals"] {
            assert!(!tools.iter().any(|t| t.contains(forbidden)), "{forbidden} reachable: {tools:?}");
        }
        assert_eq!(classify(&opts), CapabilityClass::FullAgentic);
    }

    #[test]
    fn the_bridge_confines_writes_to_the_workspace_and_keeps_the_wiki_read_only() {
        let (dir, wiki, repo, workspace) = fixture();
        let opts = research(&wiki, &repo, &workspace);
        assert_eq!(opts.cwd.as_deref(), Some(workspace.canonicalize().unwrap().as_path()));
        assert!(opts.restrict_env);
        assert!(opts.env.iter().any(|(k, v)| k == crate::codex_tools::CLAUDE_BRIDGE_ENV && v == "1"));
        assert!(!opts.env.iter().any(|(k, _)| k.starts_with("DISCORD_")));
        assert_eq!(opts.session_id.as_deref(), Some("draft_research:email:m-1"));
        let launch_dir = dir.path().join("launch");
        std::fs::create_dir(&launch_dir).unwrap();
        let launch = crate::codex_tools::BridgeLaunch::prepare(&opts, &launch_dir).unwrap();
        let policy: serde_json::Value =
            serde_json::from_slice(&std::fs::read(launch.policy_path).unwrap()).unwrap();
        assert_eq!(policy["write_roots"], serde_json::json!([workspace.canonicalize().unwrap()]));
        let reads: Vec<String> = policy["read_roots"].as_array().unwrap().iter()
            .map(|r| r.as_str().unwrap().to_string()).collect();
        assert!(reads.contains(&wiki.canonicalize().unwrap().display().to_string()), "{reads:?}");
        assert_eq!(policy["workspace_shell"], crate::yolo_preset::SHELL_AVAILABLE);
        assert!(policy["environment"].get(crate::codex_tools::CLAUDE_BRIDGE_ENV).is_none(),
            "the marker selects the launch and never reaches a command");
    }

    #[test]
    fn claude_runs_every_file_and_command_tool_through_the_bridge_with_native_web() {
        let (_dir, wiki, repo, workspace) = fixture();
        let opts = research(&wiki, &repo, &workspace);
        let launch = crate::codex_tools::ClaudeBridgeLaunch::prepare(&opts).unwrap();
        let args = launch.args();
        let value = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert_eq!(value("--tools").as_deref(), Some("WebSearch,WebFetch"), "the only native tools");
        let allowed = value("--allowedTools").unwrap();
        for tool in ["mcp__jarvis__Read", "mcp__jarvis__Bash", "mcp__jarvis__Write", "WebSearch", "WebFetch",
                     "mcp__memory__memory_search"] {
            assert!(allowed.split(' ').any(|t| t == tool), "{tool} not allowed: {allowed}");
        }
        assert!(!allowed.split(' ').any(|t| t == "Bash" || t.starts_with("Bash(")), "no host shell: {allowed}");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&launch.config_path).unwrap()).unwrap();
        let mut servers: Vec<_> = config["mcpServers"].as_object().unwrap().keys().cloned().collect();
        servers.sort();
        assert_eq!(servers, ["jarvis", "memory"]);
    }

    #[test]
    fn a_workspace_is_private_and_removed_when_dropped_and_swept_after_a_crash() {
        use std::os::unix::fs::PermissionsExt;
        let state = tempfile::tempdir().unwrap();
        let path = {
            let workspace = DraftWorkspace::create_in(state.path()).unwrap();
            let path = workspace.path().to_path_buf();
            assert!(path.starts_with(state.path().join(WORKSPACES_DIR)));
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
            std::fs::write(path.join("notes.txt"), "scratch").unwrap();
            path
        };
        assert!(!path.exists(), "dropped workspace is removed");
        let leftover = state.path().join(WORKSPACES_DIR).join("crashed");
        std::fs::create_dir_all(&leftover).unwrap();
        sweep(state.path());
        assert!(!leftover.exists(), "startup sweep removes crash leftovers");
    }

    struct Recording {
        calls: Arc<Mutex<Vec<ReasonerOpts>>>,
        fail_bridged: bool,
    }

    #[async_trait::async_trait]
    impl Reasoner for Recording {
        async fn call(&self, opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
            self.calls.lock().unwrap().push(opts.clone());
            let bridged = opts.env.iter().any(|(k, _)| k == crate::codex_tools::CLAUDE_BRIDGE_ENV);
            if bridged && self.fail_bridged {
                anyhow::bail!("claude unavailable");
            }
            Ok(if bridged { "researched" } else { "classic" }.into())
        }
    }

    #[tokio::test]
    async fn research_drafting_falls_back_to_the_classic_draft_when_it_cannot_run() {
        let _guard = crate::reasoner::audit_env_guard();
        let state = tempfile::tempdir().unwrap();
        std::env::set_var(crate::state_dir::STATE_HOME_ENV, state.path());
        let (_dir, wiki, _repo, _workspace) = fixture();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ok = Recording { calls: Arc::clone(&calls), fail_bridged: false };
        let answer = research_draft(&ok, "sys".into(), Some(wiki.clone()), "email:m-2", "hi").await.unwrap();
        if crate::yolo_preset::SHELL_AVAILABLE {
            assert_eq!(answer, "researched");
            assert_eq!(calls.lock().unwrap().len(), 1);
        }
        calls.lock().unwrap().clear();
        let failing = Recording { calls: Arc::clone(&calls), fail_bridged: true };
        let answer = research_draft(&failing, "sys".into(), Some(wiki.clone()), "email:m-3", "hi").await.unwrap();
        assert_eq!(answer, "classic", "a failed research call retries as the classic draft");
        calls.lock().unwrap().clear();
        let answer = research_draft(&ok, "sys".into(), None, "email:m-4", "hi").await.unwrap();
        assert_eq!(answer, "classic", "no wiki, no research");
        assert_eq!(calls.lock().unwrap().len(), 1);
        std::env::remove_var(crate::state_dir::STATE_HOME_ENV);
        let leftovers = std::fs::read_dir(state.path().join("augmentagent").join(WORKSPACES_DIR)).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0, "no workspace outlives its call");
    }
}
