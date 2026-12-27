// Brain view page script (#3097). Loads after /js/brain.js and the vendored
// /vendor/brain-graph/graph.js. It fetches the wiki graph (#3095), maps it for
// the renderer, follows wiki_touch / wiki_changed on /api/web/events, keeps the
// "Now" ticker and the selected-page details, and adds edge-kind and stale-only
// filters to the renderer's own filter panel. The pure helpers are on
// window.BrainPage so test/brain.fragments.test.js can check them.
(function () {
  "use strict";
  var EDGE_KINDS = ["link", "org", "cosource"];
  var EDGE_LABELS = { link: "Links", org: "Org", cosource: "Co-source" };
  var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
  var SLUG_RE = /^[A-Za-z0-9][A-Za-z0-9_.-]*$/;
  var own = function (o, k) { return Object.prototype.hasOwnProperty.call(o, k); };
  var ESC = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
  var esc = function (s) { return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) { return ESC[c]; }); };

  // --- the graph JSON mapped as toBrainData() in src/web/brain.logic.ts does (the test checks they agree) ---

  function nodeHref(id, kind) {
    var m = kind === "ghost" ? null : /^people\/([^/]+?)(?:\.md)?$/.exec(id);
    return m && SLUG_RE.test(m[1]) ? "/people/" + encodeURIComponent(m[1]) : "";
  }

  function edgeStyleIndex(kind, weight) {
    if (kind === "org") return 1;
    if (kind === "cosource") return 2 + Math.max(0, Math.min(2, Math.round(weight || 1) - 1));
    return 0;
  }


  function groupsOf(graph, cfg) {
    var names = [];
    var add = function (name) { if (name && name !== "ghost" && names.indexOf(name) < 0) names.push(name); };
    var listed = (graph.groups || []).map(function (g) { return typeof g === "string" ? g : g && g.name; });
    var seen = listed.concat(graph.nodes.filter(function (n) { return n.kind !== "ghost"; }).map(function (n) { return n.group; }));
    Object.keys(cfg.sectionColors).forEach(function (s) { if (seen.indexOf(s) >= 0) add(s); });
    seen.forEach(add);
    var extra = 0;
    return names.map(function (name) {
      return { name: name, prefixes: [name + "/"], color: own(cfg.sectionColors, name) ? cfg.sectionColors[name] : cfg.extraColors[extra++ % cfg.extraColors.length] };
    });
  }

  // --- colour by recency (#3645) ---

  /** Pages ranked by the calendar day they are current as of, not scaled by date, so one very old page
   *  does not flatten the rest. `bands[i]` is nodes[i]'s colour, 0 oldest to 4 newest, -1 with no date. */
  function recency(nodes) {
    var DAY = 86400000, TOP = 4;
    var days = nodes.map(function (n) {
      return n.kind !== "ghost" && typeof n.as_of_ms === "number" && n.as_of_ms > 0 ? Math.floor(n.as_of_ms / DAY) : null;
    });
    var dated = Array.from(new Set(days.filter(function (d) { return d !== null; }))).sort(function (a, b) { return a - b; });
    var rank = new Map(dated.map(function (d, i) { return [d, dated.length > 1 ? Math.round((i / (dated.length - 1)) * TOP) : TOP]; }));
    return {
      bands: days.map(function (d) { return d === null ? -1 : rank.get(d); }),
      oldest: dated.length ? dated[0] * DAY : null,
      newest: dated.length ? dated[dated.length - 1] * DAY : null,
      undated: nodes.filter(function (n, i) { return n.kind !== "ghost" && days[i] === null; }).length,
    };
  }

  function recencyLegend(scale, cfg) {
    var item = function (color, name, extra) {
      return '<span><i style="background:' + esc(color) + '" aria-hidden="true"></i><b>' + esc(name) + "</b>" + (extra ? " " + esc(extra) : "") + "</span>";
    };
    var bands = cfg.recency, last = bands.length - 1, out = "";
    if (scale.oldest !== null && scale.oldest === scale.newest) out = item(bands[last].color, "All dated pages", day(scale.newest));
    else if (scale.oldest !== null) out = bands.map(function (b, i) { return item(b.color, b.name, i === 0 ? day(scale.oldest) : i === last ? day(scale.newest) : ""); }).join(" ");
    if (scale.undated) out += " " + item(cfg.noDateColor, "No date", scale.undated + (scale.undated === 1 ? " page" : " pages"));
    return out;
  }

  /** `scale` (from recency(whole.nodes)) colours pages by age instead of by section. It is made from the
   *  whole graph, so filtering does not shift the colours. */
  function toRenderer(graph, cfg, scale, whole) {
    var data = bySection(graph, cfg);
    if (!scale) return data;
    var band = new Map(whole.nodes.map(function (n, i) { return [n.id, scale.bands[i]]; }));
    data.groups = cfg.recency.map(function (b) { return { name: b.name, prefixes: [], color: b.color }; });
    data.notes.forEach(function (n) { n.group = band.has(n.id) ? band.get(n.id) : -1; });
    return data;
  }

  function bySection(graph, cfg) {
    var groups = groupsOf(graph, cfg);
    var groupIndex = new Map(groups.map(function (g, i) { return [g.name, i]; }));
    var index = new Map();
    var notes = graph.nodes.map(function (n, i) {
      index.set(n.id, i);
      var ghost = n.kind === "ghost";
      var stale = !ghost && n.freshness === "stale", unknown = !ghost && n.freshness === "unknown";
      var review = !ghost && n.review_pending === true;
      return { id: n.id, title: n.title || n.id, folder: n.id.indexOf("/") >= 0 ? n.id.slice(0, n.id.lastIndexOf("/")) : "",
        degree: n.degree || 0, unresolved: ghost, group: ghost || !groupIndex.has(n.group) ? -1 : groupIndex.get(n.group),
        href: nodeHref(n.id, n.kind), ring: review ? cfg.reviewRing : stale ? cfg.staleRing : "", fade: unknown && !review ? cfg.unknownFade : 1 };
    });
    var resolve = function (end) {
      if (typeof end === "number") return Number.isInteger(end) && end >= 0 && end < notes.length ? end : -1;
      return index.has(end) ? index.get(end) : -1;
    };
    var edges = [];
    graph.edges.forEach(function (e) {
      var s = resolve(e.source), t = resolve(e.target);
      if (s >= 0 && t >= 0 && s !== t) edges.push([s, t, edgeStyleIndex(e.kind, e.weight)]);
    });
    var gen = graph.generated_at_ms;
    return { notes: notes, edges: edges, groups: groups, edgeStyles: cfg.edgeStyles.slice(), generatedAtMs: gen == null ? null : gen };
  }

  // --- page filters the renderer does not have: stale pages only, and edge kinds ---

  /** A copy of the graph with edges keyed by node id; `f` is {staleOnly, off: [edge kinds]}. */
  function filterGraph(graph, f) {
    var all = graph.nodes;
    var nodes = f.staleOnly ? all.filter(function (n) { return n.kind !== "ghost" && n.freshness === "stale"; }) : all.slice();
    var kept = new Set(nodes.map(function (n) { return n.id; }));
    var idOf = function (end) { return typeof end === "number" ? (all[end] ? all[end].id : null) : end; };
    var edges = [];
    graph.edges.forEach(function (e) {
      var s = idOf(e.source), t = idOf(e.target);
      if (kept.has(s) && kept.has(t) && f.off.indexOf(e.kind) < 0) edges.push({ source: s, target: t, kind: e.kind, weight: e.weight });
    });
    return { nodes: nodes, edges: edges, groups: graph.groups, generated_at_ms: graph.generated_at_ms };
  }

  // --- the Now ticker and the selected-page details ---

  function pushTouch(list, touch, max) { return [touch].concat(list).slice(0, max || 5); }
  function tickerLine(touch, title) { return (touch.actor || "agent") + " → " + (title || String(touch.path || "").replace(/\.md$/, "")); }

  /** The node id a touched path names: as given, with ".md", or without it. */
  function resolveId(p, has) {
    var id = String(p || "").replace(/^\/+/, "");
    var tries = [id, id + ".md", id.replace(/\.md$/, "")];
    for (var i = 0; i < tries.length; i++) if (tries[i] && has(tries[i])) return tries[i];
    return null;
  }

  function ago(ms) {
    return ms < 60000 ? "just now" : ms < 3600000 ? Math.floor(ms / 60000) + "m ago"
      : ms < 86400000 ? Math.floor(ms / 3600000) + "h ago" : Math.floor(ms / 86400000) + "d ago";
  }

  // as_of is a calendar day, so it reads in UTC.
  function day(ms) {
    var d = new Date(ms);
    return MONTHS[d.getUTCMonth()] + " " + d.getUTCDate() + ", " + d.getUTCFullYear();
  }

  /** [label, value] rows for the selected page. Owner-only tags are left out. */
  function cardRows(node, touch, now, cfg) {
    var ghost = node.kind === "ghost";
    var rows = [["Group", ghost ? "Not created yet" : node.group || "Other"]];
    if (!ghost) {
      var fr = node.freshness || "unknown";
      rows.push(["Freshness", fr.charAt(0).toUpperCase() + fr.slice(1) + (node.as_of_ms ? " · as of " + day(node.as_of_ms) : "")]);
      if (node.review_pending) rows.push(["Review", "A cited source was deleted; keep, edit or remove the claims"]);
      var tags = (node.tags || []).filter(function (t) { return cfg.ownerOnlyTags.indexOf(t) < 0; });
      if (tags.length) rows.push(["Tags", tags.join(", ")]);
    }
    rows.push(["Links", String(node.degree || 0)]);
    rows.push(["Last touched", touch
      ? String(touch.kind || "read").replace("_", " ") + " by " + (touch.actor || "agent") + " · " + ago(Math.max(0, now - touch.at_ms))
      : "Not this session"]);
    return rows;
  }

  window.BrainPage = { toRenderer: toRenderer, filterGraph: filterGraph, pushTouch: pushTouch, tickerLine: tickerLine, resolveId: resolveId, cardRows: cardRows,
    recency: recency, recencyLegend: recencyLegend };

  // --- wiring (only on the Brain page) ---

  var root = document.getElementById("brain-page");
  if (!root || !window.Brain || typeof GS !== "object") return;
  var cfg = JSON.parse(root.dataset.config || "{}");
  var byId = function (id) { return document.getElementById(id); };
  var statusEl = byId("g-status"), nowEl = byId("brain-now"), detailEl = byId("brain-detail"), legendEl = byId("brain-legend");
  var state = { raw: null, byId: new Map(), touches: new Map(), ticker: [], focus: root.dataset.focus || "", filter: { staleOnly: false, off: [] } };
  var has = function (id) { return state.byId.has(id); };

  // Remembered in the browser; storage can be blocked, and then it lasts for this visit.
  var COLOUR_KEY = "brain.colourBy";
  try { state.byAge = localStorage.getItem(COLOUR_KEY) === "recency"; } catch (err) { state.byAge = false; }

  function render() {
    if (!state.raw) return;
    var scale = state.byAge ? recency(state.raw.nodes) : null;
    legendEl.hidden = !scale;
    legendEl.innerHTML = scale ? recencyLegend(scale, cfg) : "";
    window.Brain.setData(toRenderer(filterGraph(state.raw, state.filter), cfg, scale, state.raw));
  }

  function load() {
    fetch("/api/web/brain/graph", { credentials: "same-origin", headers: { accept: "application/json" } })
      .then(function (r) {
        if (r.status === 404) throw new Error("The brain graph is not available on this server yet.");
        if (r.status === 401) throw new Error("Sign in again to see the brain graph.");
        if (!r.ok) throw new Error("Could not load the brain graph (" + r.status + ").");
        return r.json();
      })
      .then(function (g) {
        if (!g || !Array.isArray(g.nodes) || !Array.isArray(g.edges)) throw new Error("The brain graph came back empty.");
        state.raw = g;
        state.byId = new Map(g.nodes.map(function (n) { return [n.id, n]; }));
        render();
        var id = state.focus && resolveId(state.focus, has);
        state.focus = "";
        if (id) window.Brain.focus(id);
        renderDetail();
      })
      .catch(function (err) { statusEl.textContent = err.message; });
  }

  function renderTicker() {
    nowEl.innerHTML = state.ticker.map(function (t) {
      var n = state.byId.get(t.path);
      return '<li><button type="button" data-id="' + esc(n ? t.path : "") + '" class="brain-now-' + esc(t.kind) + '">' + esc(tickerLine(t, n && n.title)) + "</button></li>";
    }).join("");
  }

  // --- history and sources of the selected page, fetched when a section is opened (#3646) ---

  var detailId = null;
  function moreSections() {
    return [["history", "History"], ["sources", "Sources"]].map(function (s) {
      return '<details class="brain-more" data-section="' + s[0] + '"><summary>' + s[1] + "</summary><div data-body></div></details>";
    }).join("");
  }

  function pageUrl(kind, id, version) {
    // Node ids may leave out the extension; the server wants the file.
    return "/web/brain/page/" + kind + "?id=" + encodeURIComponent(/\.md$/.test(id) ? id : id + ".md") + (version ? "&version=" + encodeURIComponent(version) : "");
  }

  // `toggle` does not bubble, so listen in the capture phase.
  detailEl.addEventListener("toggle", function (e) {
    var d = e.target, body = d.open && d.querySelector("[data-body]");
    if (!body || d.dataset.loaded) return;
    d.dataset.loaded = "1";
    body.textContent = "Loading…";
    var url = pageUrl(d.dataset.version ? "diff" : d.dataset.section, detailId, d.dataset.version);
    fetch(url, { credentials: "same-origin" })
      .then(function (r) {
        if (!r.ok) throw new Error(r.status === 401 ? "Sign in again to see this." : "Could not load this.");
        return r.text();
      })
      .then(function (html) { body.innerHTML = html; }) // escaped by the server
      .catch(function (err) { body.textContent = err.message; delete d.dataset.loaded; });
  }, true);

  function renderDetail() {
    var n = GS.selId ? state.byId.get(GS.selId) : null;
    if (!n) { detailEl.hidden = true; detailEl.innerHTML = ""; detailId = null; return; }
    var href = nodeHref(n.id, n.kind);
    // The card redraws on every touch; the sections below it only when another page is selected.
    if (detailId !== n.id) {
      detailId = n.id;
      detailEl.innerHTML = '<div id="brain-detail-card"></div>' + (n.kind === "page" ? moreSections() : "");
    }
    byId("brain-detail-card").innerHTML = '<div class="brain-detail-head"><h2>' + esc(n.title || n.id) + "</h2>" +
      (href ? '<a class="j-btn-text j-btn-solid" href="' + esc(href) + '">Open</a>' : "") + "</div><dl>" +
      cardRows(n, state.touches.get(n.id), Date.now(), cfg).map(function (r) { return "<dt>" + esc(r[0]) + "</dt><dd>" + esc(r[1]) + "</dd>"; }).join("") + "</dl>";
    detailEl.hidden = false;
  }

  function extendPanel() {
    var el = byId("g-panel"), unres = byId("g-unres");
    if (unres && unres.previousElementSibling) unres.previousElementSibling.textContent = "Ghosts";
    // Undated pages have no recency group, so the renderer files them under "Other".
    if (state.byAge) el.querySelectorAll('[data-g="Other"] .lbl').forEach(function (l) { l.textContent = "No date"; });
    el.insertAdjacentHTML("afterbegin", '<div class="g-sub" id="brain-colour-label">Colour by</div><div class="g-chips" role="group" aria-labelledby="brain-colour-label">' +
      [["section", "Section"], ["recency", "Recency"]].map(function (c) {
        return '<button type="button" class="g-chip" data-colour="' + c[0] + '" aria-pressed="' + ((c[0] === "recency") === state.byAge) + '"><span>' + c[1] + "</span></button>";
      }).join("") + "</div>");
    el.querySelectorAll("[data-colour]").forEach(function (b) {
      b.onclick = function () {
        state.byAge = b.dataset.colour === "recency";
        try { localStorage.setItem(COLOUR_KEY, b.dataset.colour); } catch (err) { /* this visit only */ }
        render();
      };
    });
    el.insertAdjacentHTML("beforeend", '<div class="g-sub brain-panel-sub">Edges</div><div class="g-chips">' +
      EDGE_KINDS.map(function (k) {
        return '<button type="button" class="g-chip" data-edge="' + k + '" aria-pressed="' + (state.filter.off.indexOf(k) < 0) + '"><span class="lbl">' + EDGE_LABELS[k] + "</span></button>";
      }).join("") + '</div><label class="g-row"><span>Stale pages only</span><input type="checkbox" id="g-stale"' + (state.filter.staleOnly ? " checked" : "") + "></label>");
    el.querySelectorAll("[data-edge]").forEach(function (b) {
      b.onclick = function () {
        var k = b.dataset.edge, off = state.filter.off;
        state.filter.off = off.indexOf(k) < 0 ? off.concat([k]) : off.filter(function (x) { return x !== k; });
        render();
      };
    });
    byId("g-stale").onchange = function (e) { state.filter.staleOnly = e.target.checked; render(); };
  }

  // graph.js declares gCard/gPanel as global functions and calls them by name, so wrapping them here
  // adds our details and filters every time the renderer redraws its card or filter panel.
  var baseCard = window.gCard, basePanel = window.gPanel;
  window.gCard = function () { baseCard.apply(this, arguments); renderDetail(); };
  window.gPanel = function () { basePanel.apply(this, arguments); extendPanel(); };

  // A ticker entry turns the brain to face its page.
  nowEl.addEventListener("click", function (e) { var b = e.target.closest("button[data-id]"); if (b && b.dataset.id) window.Brain.focus(b.dataset.id); });

  function onTouch(d) {
    if (!d || typeof d.path !== "string") return;
    var id = resolveId(d.path, has);
    var t = { path: id || d.path, kind: d.kind, actor: typeof d.actor === "string" ? d.actor : "", at_ms: typeof d.at_ms === "number" ? d.at_ms : Date.now() };
    if (id) { state.touches.set(id, t); window.Brain.touch(id, d.kind); }
    state.ticker = pushTouch(state.ticker, t);
    renderTicker();
    if (id && GS.selId === id) renderDetail();
  }

  var refetch = 0;
  if (window.EventSource) {
    var es = new EventSource("/api/web/events");
    es.addEventListener("wiki_touch", function (e) {
      try { onTouch(JSON.parse(e.data)); } catch (err) { /* a malformed event is skipped */ }
    });
    // Debounced: an ingest can write many pages at once. setData keeps node positions.
    es.addEventListener("wiki_changed", function () { clearTimeout(refetch); refetch = setTimeout(load, 400); });
  }
  load();
})();
