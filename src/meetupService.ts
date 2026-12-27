// meetupService.ts — typed wrapper around the Meetup readers in scripts/, so
// the agent and the standalone CLIs share one implementation of each.
// scripts/meetup-events-ssr.mjs reads the server-rendered page and is the
// source (#1389). AUGMENTAGENT_MEETUP_GRAPHQL=1 selects the persisted-query
// client in scripts/meetup-events.mjs, whose hashes rot with every Meetup
// frontend release.

import path from "path";
import { pathToFileURL } from "url";

export interface MeetupEvent {
  id: string;
  title: string;
  url: string;
  status: string; // ACTIVE | CANCELLED | PAST | DRAFT
  dateTime: string | null;
  endTime: string | null;
  isOnline: boolean;
  eventType: string; // PHYSICAL | ONLINE | HYBRID
  going: number | null;
  maxTickets: number | null;
  venue: { name: string; address: string; city: string; state: string } | null;
  recurrence: string | null;
  photo: string | null;
  description: string | null;
}

export interface MeetupEventsResult {
  group: { id: string } | null;
  /** null when the source cannot tell: there are at least `events.length`. */
  totalCount: number | null;
  events: MeetupEvent[];
}

type FetchGroupEvents = (
  urlname: string,
  opts?: { kind?: "upcoming" | "past"; limit?: number; cutoff?: string }
) => Promise<MeetupEventsResult>;

// dist/meetupService.js and src/meetupService.ts are both one level under the
// repo root, so ../scripts/ resolves the same in dev (ts-node) and prod (dist).
function scriptUrl(): string {
  const graphql = ["1", "true", "on"].includes(
    (process.env.AUGMENTAGENT_MEETUP_GRAPHQL ?? "").trim().toLowerCase()
  );
  const script = graphql ? "meetup-events.mjs" : "meetup-events-ssr.mjs";
  return pathToFileURL(path.join(__dirname, "..", "scripts", script)).href;
}

async function loadFetcher(): Promise<FetchGroupEvents> {
  // import() caches the module itself.
  const mod = (await import(scriptUrl())) as { fetchGroupEvents: FetchGroupEvents };
  return mod.fetchGroupEvents;
}

/**
 * Fetch a Meetup group's events. Public groups need no auth.
 *
 * @param urlname  group slug from meetup.com/<urlname>/ (e.g. "code-coffee-philly")
 */
export async function getGroupEvents(
  urlname: string,
  opts: { kind?: "upcoming" | "past"; limit?: number; cutoff?: string } = {}
): Promise<MeetupEventsResult> {
  const fetchGroupEvents = await loadFetcher();
  return fetchGroupEvents(urlname, opts);
}
