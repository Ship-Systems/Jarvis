# Legion resource protection — spec

Status: **audited 2026-12-13 (pass A + B + 52-seam pass C); all decisions confirmed by Nolan 2026-12-13; building**
Owner: Nolan · Implementer: Jarvis, via PRs to `Ship-Systems/Jarvis` (the `origin` remote of `~/AugmentAgent` on Legion)
Last updated: 2026-12-13

Units: **GiB = 1024³ bytes** everywhere in this spec. "Idle" has a per-rule definition (§11 Glossary); never assume one.

---

## 1. Problem

On 2026-12-13 Legion's root volume (`/`, 148 GiB) was at **100% (655 MB free)**. Nothing alerted. The box's other
volumes were nearly empty: `/mnt/store` 156 GiB free, `/mnt/build` 92 GiB free, `/mnt/archive` (916 GiB HDD) 861 GiB free.

What filled root (measured that day, before cleanup):

| Path | Size | Cause |
|---|---|---|
| `~/.local/share/augmentagent/imessage-bundle/.git` | 35 GiB | The Mac mini commits a 50 MB `messages.md` every 2 min; Legion `git pull`s. Fetches under 100 objects are exploded into loose objects (`fetch.unpackLimit` default 100), and nothing repacked them. 39,419 loose objects vs 238 MB packed. |
| `~/.local/state/augmentagent` | 13 GiB | Hand-made safety copies, no retention: `autopr-workflow.legion-frozen.sqlite3` (4.8 GB), `backups/data.db.bak-discord-reset-*` (3.1 GB), `phone-rollout-673e7311/before-guild-binding-*/` (2.6 GB). |
| `~/AugmentAgent/.self-improve-worktrees` | 7.6 GiB | 218 worktrees, 138 with mtime older than 14 days. No retention. |
| `~/.codex`, `~/.claude`, `~/.cache` | ~19 GiB | Agent CLI sessions/packages and tool caches. After the manual cache clear below, the reclaimable remainder is ~5 GiB of Claude transcripts plus ~2 GiB of caches; the rest is report-only (D8). |

Not the problem: CPU (load ~1 on 12 cores) and memory pressure (PSI memory 0, no OOM kills in 7 days).

### Done already (manual, 2026-12-13): root 655 MB → 47 GiB free
- iMessage bundle replaced by a `--depth 1` clone (79 MB); `fetch.unpackLimit=1`, `transfer.unpackLimit=1`. Full history stays on GitHub. Verified pulling afterwards (0 loose objects).
- Same unpackLimit config + repack on the other three mirrors: transcripts 30→5 MB, apple-notes 124→11 MB, whatsapp 177→14 MB.
- The three safety copies were zstd-compressed in place (10.5 GB → ~1.2 GB): `autopr-workflow.legion-frozen.sqlite3.zst`, `backups/data.db.bak-discord-reset-202611281641.zst`, `phone-rollout-673e7311/before-guild-binding-1792688054.tar.zst`.
- `~/.cache/{chrome-devtools-mcp,pip,node-gyp}` and Chrome HTTP caches cleared.
- One leaking interactive Claude session (21 days old, 7.6 GB swap) killed at Nolan's request: swap 17 → 9.4 GiB.
- **Deliberately not done:** `cargo clean` in `~/AugmentAgent/target`. Every Jarvis unit runs `target/release/augmentagent`, so cleaning it breaks them all. The existing hourly `disk prune` already bounds that dir. This is a **non-goal** (§4), not a gap.

None of that is structural except the mirror config, and that only holds for the four repos it was applied to.

### Why nothing alerted (root cause, found 2026-12-13 while filing issues)
Disk alerting already existed. `autopr-health` runs every 2 h with `--notify`. It raises `disk-low` for any filesystem under the admission floor (25 GiB) and `disk-shrinking` for fast drops, and delivers them to Discord through the notify router. It last posted on Dec 3.
Since #3037, `run_for_role` returns right away on a `DaemonOnly` host ("auto-ship worker hosted remotely (daemon-only)"), *before* any check runs. Legion became daemon-only when the worker moved, so from then on it never checked its own disks.
A second bug: the `/mnt/build` label rendered as "registered build output and …" repeated 27 times.
→ **Stage 0** fixes both: disk findings run on every host role.

## 2. What already exists (do not rebuild)

| Mechanism | What it guarantees | Kind |
|---|---|---|
| `augmentagent-disk-prune.timer` (hourly at :37) → oneshot `augmentagent-disk-prune.service`: `disk prune`, `log-rotate`, `-ops-archive sync`, `deploy prune` (only `ops-archive` is `-`-prefixed, so an earlier failure skips the rest). `Nice=19`, `IOSchedulingClass=idle`. Its Description still says "daily"; fix it when the unit is edited. | Cargo target dirs, gate caches, verifier retention, logs and deploy snapshots stay bounded | Structural, for those paths only |
| `augmentagent disk status` | Prints free space for every filesystem holding build output or state | Reuse its mount-reading code (D6) |
| Build-lease check inside `disk prune` (`build_procs()`) | Never prunes a cargo target in use. It only knows cargo/rustc processes; it is **not** a general live-check. | Structural, narrow |
| `disk::floor_refusal` / `AUGMENTAGENT_GATE_MIN_FREE_GB` (default 15, GiB), checked on the **gate target's filesystem** | A build gate refuses to start below the floor | Structural, but alerts nobody, and only for the build volume |
| `augmentagent.service`: MemoryHigh 8G, MemoryMax 10G, **MemorySwapMax=0**, TasksMax 2048, CPUQuota 400% | The daemon can't take the whole box, and never swaps | Structural |
| `AUGMENTAGENT_AUTOPR_DAILY_CAP=40` | Bounded autoship builds per day. The counter is in memory, so a restart resets it. | Partial |
| `deploy prune` owns `deploy-snapshots`, `deploy-backups`, `deploy-artifacts`, `rollbacks` (some on `/mnt/archive/augmentagent/`) | Deploy artifacts are bounded | Structural. **This spec does not touch them.** |
| Discord approval bot (`augmentagent-approval-discord`) | Can post to the approval channel and @mention the owner | — |
| Notify router (`notify_owner_of`, producer/class routing; Discord `Delivered(Posted)`, Slack optional) | One owner-notification path with delivery outcomes | **Reused by D5 for every Discord message** |
| `autopr-health` `disk-low` / `disk-shrinking` findings (2 h) | Alerts below the 25 GiB admission floor / on fast drops | Fixed in stage 0. In stage 1, disk alerting moves to `resource watch` and these two findings are removed, so there is one home for disk alerts. |
| `augmentagent-dashboard` (Node/Express, EJS views, `src/dashboard.ts`; served at `jarvis.shipsystems.ai`) | Web UI | Gets a panel (D5) |

## 3. Decisions

✅ = confirmed by Nolan, with date and scope. D1–D4, D6, D7 were confirmed as a set on 2026-12-13 (OT10).

### D1. One janitor: the hourly prune unit hosts every cleanup action
New cleanup steps are added as **`-`-prefixed `ExecStart=` lines** in `augmentagent-disk-prune.service`, in this order:
`disk prune` → `disk scan` (D6) → `registry apply` (D2/D3/D8/D9) → `mirrors maintain` (D4) → `worktrees prune` (D7) → `session reap` (D10) → `log-rotate` → `-ops-archive sync` → `deploy prune`.
The existing `disk prune` and `log-rotate` lines also get a `-` prefix, so one failing step never skips the rest. Each step logs its own failure, and `resource watch` (D6) reports a step whose last success is older than 3 h.
No separate cron jobs or shell scripts. **Why:** one owner, one schedule at idle priority, and it already exists. Two janitors on one disk would fight.
*Alerting and live measurement are deliberately not in this unit.* See D6: the watcher must survive this unit dying.

### D2. A declared retention registry
A registry entry is: `name` (unique id) · `path glob` · `owner` · `rule` · `action` · `live-check` · `idle basis`.
- **rule:** a list of predicates combined with a stated `all` / `any`: `idle_days > N`, `keep_last N` (per entry, newest by mtime), `group_size_cap X GiB` (summed over all of the entry's matches and removed oldest-first until under cap).
- **action:** `delete` · `compress` (zstd, in place, never re-compresses `*.zst`) · `move-to-archive` · `report-only`.
- **live-check:** a closed set of named probes, each returning `live` / `not-live` / `unknown`: `open_fd` (any process holds a file under the path open, via a `/proc/*/fd` scan), `cwd_under`, `lock_held` (a `flock` attempt fails; a stale lock file alone does not count), `cargo_lease` (the existing check). **`unknown` means skip.** Every `delete` and `move-to-archive` entry has at least `open_fd`.
- **idle basis** default: `max(mtime)` over the entry's files. Never atime: root is `relatime`, and readers such as `jsonlLogs` would keep files "fresh" forever.
- **Paths are matched on the literal (pre-symlink) path; bytes are attributed to the canonicalized path's volume.** Walks never follow symlinks that leave the volume.
- The paths existing `disk prune` / `deploy prune` already manage are registered as `report-only` entries with `owner: disk prune` or `owner: deploy prune`. The registry is then the single list of known paths, and it never fights those commands.
- A skipped entry (live, unknown, or archive unavailable) is counted in the status file (`registry_skips`). An entry skipped for 7 consecutive days raises a warn alert.
**Why:** the 13 GiB of safety copies existed because nobody owned them. With the registry, ownership is something code can check.

### D3. Safety copies live on `/mnt/archive`, through one helper
Scope: **safety copies only** (glossary). Deploy artifacts are out of scope (§2).
- `safety_copy(src, kind) -> Result<PathBuf>` writes `/mnt/archive/augmentagent/backups/<kind>/<basename>.<UTC yyyymmddThhmm>.zst`. `kind` is a required argument, one directory per kind.
- It **refuses** (returns an error, so the caller's migration aborts) when `/mnt/archive` is not a real mount (device id differs from `/`) or has < 50 GiB free. **It never falls back to root.**
- Retention, applied by `registry apply`: keep = `keep_last 3` **any** `idle_days < 30` (mtime), with a group cap of 20 GiB per kind.
- Kinds for the existing three files (moved in stage 3 without re-compressing): `autopr-frozen`, `discord-reset`, `phone-rollout-before-guild-binding`. The `phone-rollout-673e7311/` dir itself stays: it is live (the daemon holds `ipc/owner.lock` and `owner.sock` there). The registry entry targets the `*.tar.zst` file, not the dir.
- **Kind: a discipline with a backstop.** Code that writes `cp data.db x.bak` bypasses the helper. Backstop: `disk scan` flags any `*.bak*`, `*.sqlite3*` or `*.db*` file over 500 MiB on root outside a registry entry as unowned growth.

### D4. Channel mirrors are shallow, packed and maintained
**The mirror list** (the only one; D4 and stage 2 both refer to it):
`~/.local/share/augmentagent/{imessage-bundle, apple-notes-bundle, whatsapp-bundle, transcripts}`. `transcripts` is the one the fotw crate syncs; "fotw" is not a separate mirror.
**Excluded:** `~/.local/share/augmentagent/ops-archive`. Legion commits to and pushes from it, so it is not a mirror. Rewriting its history could lose unpushed commits.
Each hourly pass, `mirrors maintain`:
1. Asserts `fetch.unpackLimit=1` and `transfer.unpackLimit=1`, and re-sets them if they have drifted. **This makes the config enforced, not remembered.**
2. Skips a mirror while `index.lock` or `shallow.lock` exists.
3. Runs `git gc --auto`. Mostly redundant with git's own auto-gc, and harmless.
4. If `du -s .git` > **1 GiB** (`AUGMENTAGENT_MIRROR_CAP_GIB`), re-shallows: `fetch --depth 1 origin <branch>` → `reflog expire --expire=now --all` → `gc --prune=now`. Still over cap afterwards → one warn alert per mirror (not hourly).
5. If a pull fails because the history diverged (origin rewrote history, e.g. OT9), and the mirror has no local commits and a clean tree, it deletes and re-clones `--depth 1`. Otherwise it raises a warn alert.
**Why:** this is the failure that filled the disk. Any mirror that pulls small commits often hits it.

### D5. Alerts on low disk ✅ (2026-12-13: targets = Discord + dashboard; whole-box scope)
**Levels**, the same absolute values on every governed volume (D12):
`ok` ≥ 25 GiB free · `warn` < 25 · `urgent` < 15 · `critical` < 5 · plus **a governed volume that is not mounted is `critical`**.
The urgent threshold is a fixed 15 GiB, *independent* of `AUGMENTAGENT_GATE_MIN_FREE_GB`. That env var is tuned per gate and set to 0 in tests, so tying them together would make urgent unreachable. That both are 15 is a coincidence.
**Actions:**
- **urgent** (any governed volume) → `resource watch` writes the marker `~/.local/state/augmentagent/prune-emergency` and runs `systemctl --user start augmentagent-disk-prune.service`. systemd won't start a second copy of a oneshot that is already running. An emergency pass halves every `idle_days` threshold in the registry and clears caches down to 0, but **never** turns a `move-to-archive` into `delete` and never relaxes D7 or D10. The marker is removed when the pass ends.
- **critical** (any governed volume) → pause autoship intake. Jarvis has no global intake pause today: per-issue owner pauses and `autonomy_global_pause` cover different things. So this adds a **durable marker file** `~/.local/state/augmentagent/autoship-intake-paused` (survives restarts). `AutoPrLoop` checks it before starting a new run; runs already in flight finish. The watcher removes the marker when every governed volume is back at urgent or better, and announces both the pause and the resume.
**Discord:** plain one-shot messages through the existing notify router (`notify_owner_of`, the path `autopr-health` already delivers through). They do **not** use the `OwnerAlert` reminder machinery, which re-pings every 10 minutes. Each message names the volume and its free space.
- Sent on a per-volume *downward* crossing (ok→warn→urgent→critical, including jumps).
- One "recovered" message when a volume climbs back to **≥ 30 GiB** (hysteresis, so 25 GiB doesn't flap).
- Critical repeats at most every 6 h.
- Alert state (`last_level` per volume, `last_critical_sent_at`) lives in `~/.local/state/augmentagent/alert-state.json`. A crossing counts as delivered only after the post succeeds, so a Discord outage retries next tick instead of being lost.
**Dashboard:** a **Box health** panel: a new route and EJS view in `src/dashboard.ts`, with Node tests for fresh, stale, missing and malformed files. It only reads `resource-status.json` and never runs `df`. It shows per-volume level, swap, memory offenders, recent reaps, registry skips and the intake-paused state.

### D6. `resource watch`: a separate timer that measures and alerts
- **`augmentagent-resource-watch.timer`** runs every 5 min at normal priority (not Nice 19, not idle IO, so a busy box can't starve it). Its oneshot `augmentagent resource watch`:
  1. Measures live: statvfs plus a mounted check on each volume, swap totals from `/proc/swaps`, memory offenders from `/proc`.
  2. Computes levels and **sends Discord alerts from in-memory values first**.
  3. Writes `resource-status.json` (temp file + rename on the same filesystem). A write failure is logged and the alert is already out, so a full root can't swallow a critical alert.
- It folds in two inputs written by the prune unit: `disk-scan.json` (hourly `disk scan`) and `reap-journal.jsonl` (D10). **`resource watch` is the only writer of `resource-status.json`.**
- **Who watches the watcher:** the always-running daemon (`augmentagent.service`) checks `generated_at` in `resource-status.json` every 5 min. If it is older than `stale_after_s` (900 s, stored in the file itself so every reader uses the same number), the daemon sends one warn to Discord ("resource monitor not reporting"). The dashboard shows the same banner. If the daemon dies too, the existing liveness timer already covers that.
- `disk scan` (hourly, in the prune unit) reuses `disk status`'s mount code and writes `disk-scan.json`:
  - top consumers per registry entry;
  - **unowned growth** = paths matching no registry entry or ancestor, scanned at depth 3 under `$HOME` and depth 2 under `/mnt/store` and `/mnt/build`, compared with the previous scan stored in the same file. Reported if delta ≥ 500 MiB; top 20 only. The first scan reports none.

### D7. Self-improve worktrees: removed only when nothing can be lost
A worktree under `~/AugmentAgent/.self-improve-worktrees/` is removed (`git worktree remove`) only if **all** of these hold:
- idle > 14 d, where idle = newest mtime in the tree excluding `target/`;
- no uncommitted changes and no commits missing from its remote branch;
- PR state, read with `gh` against `origin`, is **merged**, or **closed** with the branch fully pushed;
- not live (`cwd_under` and `open_fd` probes);
- it has a branch (detached HEAD → keep).

PR state unknown (offline, rate limit, error) → **keep**. Removal deletes the local branch only if it is merged.
**Why:** "no open PR" alone would delete unpushed autoship work, and that can't be recovered. Expect the actual reclaim to be smaller than the 7.6 GiB age count. Stage 4 reports the real number.

### D8. Scope is the whole box ✅ (2026-12-13)
The registry also covers agent CLI and tool dirs, and memory covers processes outside Jarvis's cgroup (D10).
**Why:** ~19 GiB of the growth was in dirs Jarvis doesn't write but depends on. Initial non-Jarvis entries:

| name | Path | Rule | Action | Live-check | Why |
|---|---|---|---|---|---|
| `claude-transcripts` | each session under `~/.claude/projects/<proj>/`: `<uuid>.jsonl` plus its sibling `<uuid>/` dir, **moved together** | `idle_days > claude_archive_days` (D9) | `move-to-archive` to `/mnt/archive/claude-transcripts/<proj>/`, **leaving a symlink at each original path** | `open_fd` | `jsonlLogs` reads the live tree (`/invoice` and `/standup` read git, not transcripts). The symlink keeps the file readable and `claude --resume`-able at its old path. Claude Code's cleanup unlinks only the symlink. |
| `codex-sessions` | `~/.codex/sessions/**` | — | `report-only` | — | Codex stores each rollout's absolute path in `state_5.sqlite` (`threads.rollout_path`), so moving files breaks `codex resume`. |
| `codex-task-evidence` | `~/.codex/task-evidence/**` | — | `report-only` | — | PRs cite these paths. Moving breaks citations. |
| `codex-packages` | `~/.codex/packages` | — | `report-only` | — | Pinned binaries; deleting breaks codex. |
| `tool-caches` | `~/.cache/{ms-playwright,deno,pip,node-gyp,google-chrome/*/Cache}` | `group_size_cap 6 GiB`, removed oldest-first per top-level child dir by newest atime | `delete` | `open_fd` | Rebuildable. ~1.8 GiB today, so this is inert until caches grow. |

The registry is **not exhaustive** on day one. Unowned output from the first `disk scan` (e.g. `~/.codex/*.sqlite`) is expected, and Nolan triages it into entries.

### D9. Claude transcripts archive before Claude Code's own cleanup
`claude_archive_days` is **computed at runtime**: `min(21, cleanupPeriodDays − 9)`, reading `cleanupPeriodDays` from `~/.claude/settings.json` (unset → Claude Code's default of 30, giving 21).
If the result is < 7, the entry is skipped and a warn alert names the setting.
**Why:** if the archive ran after Claude Code's deletion, transcripts would be lost silently. Deriving the threshold from the setting at runtime means changing it can't silently reopen that race. A test pins the derivation.
Evidence caveat: 72 transcripts on Legion are older than 30 days. So Claude Code's cleanup doesn't run promptly, and archiving earlier is the safe side.
Backlog: the first run will move ~6,000 files. It moves the oldest first and stops after 2,000 per pass, so one pass can't run long.

### D10. Idle interactive CLI sessions are auto-reaped ✅ (2026-12-13)
**What it protects:** RAM. The Jarvis daemon can't swap (`MemorySwapMax=0`) and is allowed up to MemoryHigh 8G of the box's 15 GiB. A leaking long-lived CLI session squeezes the RAM the daemon needs and pushes the box towards OOM.
- **Eligible:** a process whose `comm` is `claude` or `codex`, whose leaf cgroup unit (from `/proc/<pid>/cgroup`) matches `app-*.scope` (Ghostty, desktop terminals), and **no component** of whose cgroup path matches `augmentagent*`. Re-check the cgroup immediately before each signal.
  SSH and tmux-over-SSH sessions live in `session-*.scope` and are **never eligible**. This is fail-safe and accepted.
- **Idle:** the tty idle time, from atime of the controlling `/dev/pts/N`, is > 72 h **and** the process started > 72 h ago. No controlling tty → never eligible.
- **Size:** the sum of `VmRSS + VmSwap` over the process and all its descendants (walked through ppid) > **2 GiB**.
- **Kill:** SIGTERM every pid in the tree, wait 30 s once, then SIGKILL survivors. At most 3 reaps per pass.
- **Record:** append to `reap-journal.jsonl`: `{at, pid, comm, cwd, tty, idle_s, freed_bytes, transcript, resume_cmd, outcome, dm_sent}`. `freed_bytes` = the tree's RSS+swap sampled just before SIGTERM.
  `resume_cmd` is `claude --resume <id>` or `codex resume <id>`. The transcript stays reachable at its path (the D8 symlink).
  Discord message after the kill, best effort. A failed message is recorded as `dm_sent: false` and the dashboard still shows the reap.
- **Toggle:** `AUGMENTAGENT_SESSION_REAP=0` in `.env` disables killing. It still logs "would reap" lines, so a disabled run doubles as a dry run. Default: on.
- **Validation:** the session killed by hand on 2026-12-13 (tty atime Nov 22, 7.6 GB) meets this rule. It would have been reaped about 3 weeks earlier. The two other idle sessions (~0.5 GiB RSS+swap each) do not.
- **memory_offenders** (report-only): top 5 processes of **any** `comm` with RSS+swap ≥ 1 GiB, with `rss_bytes, swap_bytes, cgroup, tty, idle_s, eligible`.
- **Accepted risk:** a session idle 3+ days that you meant to come back to is killed. Mitigation: its transcript stays and the message includes the resume command.

### D11. Jarvis's bulky live data moves to `/mnt/store` ✅ (2026-12-13)
Moves `~/AugmentAgent/data.db` → `/mnt/store/augmentagent/data.db` and `~/.local/share/augmentagent/` → `/mnt/store/augmentagent/share/`.
- **Units:** one drop-in, `scripts/systemd/10-store-db.conf` (it lists the units; nothing installs it), for **every unit that opens the DB** (stage 6 lists them by grepping the repo and unit files), containing `Environment=AUGMENTAGENT_DB=/mnt/store/augmentagent/data.db` and `RequiresMountsFor=/mnt/store`. The existing `AUGMENTAGENT_DB=%h/AugmentAgent/data.db` pin in `augmentagent-crm-tags.service` stays; it resolves through the symlink. **`augmentagent-resource-watch` and `augmentagent-disk-prune` get no `RequiresMountsFor`.** They must still run to report a missing `/mnt/store`.
- **Symlinks (permanent):** `~/AugmentAgent/data.db` → the new DB, and `~/.local/share/augmentagent` → the new share dir.
  Known code that falls back to the repo-root path: `crates/augmentagent-channel-core/src/reasoner.rs` (`resolve_db_path`; it canonicalizes, which is fine) and `src/db.ts` (`process.cwd()/data.db`).
  The bundled SQLite resolves symlinked DB paths and puts `-wal`/`-shm` next to the real file. A test (`crates/augmentagent-store/tests/store_volume_move.rs`) asserts that no `data.db` opener passes `O_NOFOLLOW`. Today only `yolo_threads.rs` uses it, on other files.
- **Procedure:**
  1. `systemctl --user stop 'augmentagent*'`, including the `.socket` units, and mask `augmentagent-update.timer`. Leave `resource-watch` running; it doesn't open the DB.
  2. Confirm `fuser ~/AugmentAgent/data.db*` shows nothing.
  3. `sqlite3 data.db ".backup /mnt/store/augmentagent/data.db"`. Online backup includes WAL content, which avoids the checkpoint-busy trap.
  4. `PRAGMA integrity_check` on the copy.
  5. Rename the original to `data.db.pre-store`, create the symlinks and drop-ins, `daemon-reload`, unmask, start.
- **Healthy** = 24 h with no DB errors in the journal, `integrity_check` ok again, and watch level not urgent or worse. Then Nolan deletes `data.db.pre-store` by hand. This is a deliberate manual step.
- **Rollback** (any time) = stop units, `.backup` the **live `/mnt/store` DB** back to root, remove the drop-ins and symlinks, start. This never restores the stale `.pre-store` copy, which would discard every write since the cutover.
- **Unmounted `/mnt/store`:** units with `RequiresMountsFor` won't start, and the watcher reports it as critical. To stop a stray `mkdir -p` from creating `/mnt/store/augmentagent` on root while the volume is unmounted, Nolan sets the bare mountpoint immutable (`sudo chattr +i /mnt/store` while unmounted), and the same for `/mnt/archive` (OT11). Code also checks the mount before creating anything under either path.
- Pre-existing straggler: `~/.local/share/augmentagent/data.db` is a **0-byte file** today. Investigate before the move (OT12).

### D12. Governed volumes ✅ (2026-12-13)
`/`, `/mnt/build` and `/mnt/store` all set the level **from stage 1**. `/mnt/store` already holds build targets (`augmentagent-gate-target`, `augmentagent-session-targets`), so it is worth watching before D11.
`/mnt/build` is governed for builds. Its 16 GiB swapfile is preallocated, so filling the volume doesn't break swap. Failing to mount it (`nofail`) silently drops 16 GiB of swap, and the mounted check catches that.
`/mnt/archive` is report-only, with its own warn at < 100 GiB free, so the archive filling up isn't invisible.

## 4. Non-goals
- No general monitoring stack (Prometheus, Grafana, netdata). sysstat plus D6 is enough.
- No repartitioning or resizing of volumes.
- No `cargo clean` of `~/AugmentAgent/target`, ever. `disk prune` owns it, and `target/release/augmentagent` is the live binary.
- No changes to deploy artifacts (`deploy prune` owns them).
- No swap-based alerting. Swap is shown, not alerted on. Per-process memory is handled by D10.
- No archive-side retention for Claude transcripts yet. The 100 GiB archive warn (D12) is the trigger to design one.
- Not touching the Mac mini's checkout of iMessageSync (3.1 GiB, its auto-gc works).

## 5. Accepted risks
- **iowait and IO-PSI are unreliable on kernel 7.0.0-30.** They read 75–93% all week while the NVMe was ~1.6% busy with no D-state tasks. Nothing in this spec reads them. Ends when the cause is known.
- **The IO scheduler on the NVMe is `none`, so `IOSchedulingClass=idle` has no effect.** That is acceptable because measurement and alerting run in the separate normal-priority watcher (D6).
- **A reaped session the user meant to keep** (D10). Mitigation: transcript plus resume command.
- **The D3 helper can be bypassed by hand-written copies.** Backstop: unowned-growth scan.

## 6. Open threads
| # | Question | Blocks | Owner / trigger |
|---|---|---|---|
| ~~OT10~~ | Resolved: Nolan confirmed D1–D4, D6, D7 on 2026-12-13 ("go"). | — | — |
| OT11 | `sudo chattr +i` on the bare `/mnt/store` and `/mnt/archive` mountpoints (needs sudo, done while unmounted). | D11 safety, D3 safety | Nolan, before stage 6 |
| OT12 | Why does a 0-byte `~/.local/share/augmentagent/data.db` exist? It's an earlier straggler of exactly the kind D11 guards against. | Stage 6 | Jarvis, at stage 6 start |
| OT13 | Is `whatsapp-bundle` still in use? Code calls it a legacy feed. If retired, drop it from the D4 list. | Nothing (D4 is cheap either way) | Nolan |
| OT9 | `nolanmak/iMessageSync` gets a revision of a ~50 MB file every 2 min (21,891 commits). Split `messages.md` per month so commits touch small files? A split rewrites the layout, and D4 step 5 handles the resulting divergence. | Nothing in this spec | Revisit if the GitHub repo passes 5 GiB |
| Resolved | OT1→D8, OT2→D5, OT3→D10, OT4→D11, OT5 (Mac fine), OT6 (shallow pulls verified), OT7→D9, OT8→D12 | — | — |

## 7. `resource-status.json` (written only by `resource watch`; read by the daemon's staleness check and the dashboard)

```json
{
  "schema": 1,
  "generated_at": "2026-12-13T16:40:00-05:00",
  "stale_after_s": 900,
  "level": "ok | warn | urgent | critical",
  "volumes": [
    {"mount": "/", "mounted": true, "free_bytes": 0, "total_bytes": 0, "governs_level": true, "level": "ok"},
    {"mount": "/mnt/build", "mounted": true, "free_bytes": 0, "total_bytes": 0, "governs_level": true, "level": "ok"},
    {"mount": "/mnt/store", "mounted": true, "free_bytes": 0, "total_bytes": 0, "governs_level": true, "level": "ok"},
    {"mount": "/mnt/archive", "mounted": true, "free_bytes": 0, "total_bytes": 0, "governs_level": false, "level": "ok"}
  ],
  "autoship_intake_paused": false,
  "swap": {"used_bytes": 0, "total_bytes": 0},
  "memory_offenders": [{"pid": 0, "comm": "...", "rss_bytes": 0, "swap_bytes": 0, "cgroup": "...", "tty": "pts/4 | null", "idle_s": 0, "eligible": false}],
  "reaped_sessions": [/* last 7 days from reap-journal.jsonl, newest first, max 50 */],
  "prune_steps": [{"step": "registry apply", "last_success_at": "...", "last_error": "... | null"}],
  "registry_skips": [{"entry": "claude-transcripts", "reason": "open_fd | unknown | archive_unavailable", "since": "..."}],
  "top_consumers": [/* from disk-scan.json */],
  "unowned_growth": [/* from disk-scan.json */],
  "disk_scan_at": "..."
}
```
- `level` = the worst `level` across volumes with `governs_level: true`. An unmounted governed volume is `critical`.
- Readers treat an unknown `schema`, malformed JSON, or `now − generated_at > stale_after_s` as **stale**. While stale, the panel shows the last level plus a "monitor not reporting" banner, and the daemon sends one warn.

## 8. Build order

0. **Restore disk alerting on daemon-only hosts** (stage 0, before everything else). `run_for_role` still runs the disk findings (`disk-low`, `disk-shrinking`) on a `DaemonOnly` host and notifies, while every worker-specific check stays skipped. Fix the repeated-label bug.
   Exit: tests show that a DaemonOnly role with root under the floor yields `disk-low` and a notification, with no worker findings; and that a filesystem whose label sources repeat renders each label once.

Each stage is its own PR to `Ship-Systems/Jarvis`, test-first. Existing test style (`disk_prune_tests.rs`) uses **tempdir fixtures, back-dated mtimes and child-process lease holders**, not only pure functions.
Pure-function tests apply to: level computation, alert transitions, D9 derivation, selection logic. Tempdir and process fixtures apply to: D4, the live-check probes, D7, D10.

1. **D6 watcher + D5 alerts/actions + D12 + dashboard panel + daemon staleness check.**
   Exit:
   - Pure tests for each level boundary in GiB, the worst-of rule, unmounted = critical, hysteresis at 30 GiB, the 6 h critical repeat, and delivered-only-after-post.
   - A test that a failed status-file write still sends the alert.
   - A test that the intake marker is set at critical and cleared at urgent or better, and that `AutoPrLoop` won't start a run while it exists.
   - One live alert in Discord.
   - The panel renders with fresh, stale, missing and malformed files (Node tests).
   - The daemon's stale warn fires on a back-dated file.
2. **D1 unit restructure + D4 mirrors.**
   Exit:
   - Every `ExecStart` is `-`-prefixed in the order D1 gives.
   - Config drift is re-set.
   - A mirror over the cap is re-shallowed under it.
   - A lock file means skip.
   - Divergence on a clean mirror means re-clone; on a dirty one, an alert.
   - `ops-archive` is never touched.
3. **D2 registry + D3 helper + D8/D9 entries + `disk scan`.**
   Exit:
   - One test per action, including `report-only`, and per live-check probe; `unknown` means skip.
   - The helper refuses when the archive is not a real mount or is low (tempdir that is not a mountpoint → error, no write).
   - The transcript move leaves a working symlink, and session file plus dir move together.
   - The D9 derivation, including the < 7 skip.
   - Unowned-growth thresholds.
   - The three existing `.zst` copies are moved into their kinds.
4. **D7 worktrees.**
   Exit:
   - Tests for: merged → removed; unpushed commits → kept; open PR → kept; PR unknown → kept; detached → kept; live cwd → kept.
   - A report of the actual reclaim on Legion.
5. **D10 reaper.**
   Exit:
   - Tests for: idle + big tree → reaped; idle + small (~0.5 GiB) → kept; active + big → kept; no tty → kept; `augmentagent*` cgroup → kept; `session-*.scope` → kept; process younger than 72 h → kept.
   - `=0` logs "would reap" and kills nothing.
   - Journal fields are complete.
6. **D11 move.**
   Precondition: stage 1 is live and has reported fresh for 7 days. OT11 and OT12 are closed.
   Exit:
   - `integrity_check` ok.
   - No `-wal`/`-shm` left at the old path.
   - The drop-in is on every DB-opening unit and absent from watch and prune.
   - The no-`O_NOFOLLOW` test passes.
   - 24 h healthy (D11 definition), then Nolan deletes `data.db.pre-store`.

## 9. Glossary
- **Safety copy:** a backup made by hand or by a one-off migration. Not deploy artifacts, which `deploy prune` owns.
- **Channel mirror:** one of the four repos in D4's list. Jarvis only reads it and keeps it current by pulling from a remote another machine pushes to.
- **Idle:** depends on the rule. Files and registry entries: `max(mtime)`. Worktrees: newest mtime excluding `target/`. Sessions (D10): atime of the controlling tty. These are three different measurements; don't share code or constants between them.
- **Governed volume:** a volume whose free space sets the overall `level` (`/`, `/mnt/build`, `/mnt/store`).
- The various "30" figures are unrelated: D3 backup retention (30 d), Claude Code's default cleanup (30 d), and the D5 recovery threshold (30 GiB). Never share a constant between them.
