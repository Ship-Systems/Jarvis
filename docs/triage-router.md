# Shadow triage router
Set `AUGMENTAGENT_TRIAGE_ROUTER=shadow` with installed local embeddings; every
message still calls the reasoner. Off is the default; invalid modes/config disable it.
Optional `AUGMENTAGENT_TRIAGE_ROUTER_` settings: `COST` (0.1), `EXPLORE_PCT`
(10), `MIN_SAMPLES` (100), `WINDOW` (2000), `TARGET_SKIP_RATE` (0.2).
`augmentagent triage-prefilter router-stats` reports shadow agreement and costs;
`router-evaluate` replays stored vectors chronologically without changing serving state.
Qualification measures teacher agreement, not human correctness, and never enables skips.
