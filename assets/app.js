/* polyfarmer dashboard — one script for every page (loaded deferred, after htmx). */
(function () {
  "use strict";
  var PF = (window.PF = window.PF || {});

  // ── prefs (localStorage can throw in private mode — never let it break UI) ─
  function pref(k, d) { try { return localStorage.getItem(k) || d; } catch (e) { return d; } }
  function setPref(k, v) { try { localStorage.setItem(k, v); } catch (e) {} }

  // ── util ────────────────────────────────────────────────────────────────
  function $(sel, root) { return (root || document).querySelector(sel); }
  function $$(sel, root) { return Array.prototype.slice.call((root || document).querySelectorAll(sel)); }
  function esc(s) { var d = document.createElement("div"); d.textContent = s == null ? "" : String(s); return d.innerHTML; }
  function num(v) { var n = parseFloat(v); return isFinite(n) ? n : NaN; }
  // GET an HTML fragment the way htmx does. Once the session has ended the
  // server answers with HX-Redirect and no body: the whole page goes there and
  // the promise rejects, so the caller's catch runs and nothing is inserted.
  function fetchFragmentResponse(url, signal) {
    return fetch(url, { headers: { "HX-Request": "true" }, signal: signal }).then(function (r) {
      var dest = r.headers.get("HX-Redirect");
      if (dest) { location.href = dest; throw new Error("session ended"); }
      return r;
    });
  }
  function fetchFragment(url, signal) { return fetchFragmentResponse(url, signal).then(function (r) { return r.text(); }); }
  // Older than a week: the date, and (where there's room) the time of day,
  // which the day headings above a feed don't give.
  function relTime(iso, withTime) {
    var t = new Date(iso).getTime(); if (isNaN(t)) return "";
    var s = Math.max(0, (Date.now() - t) / 1000);
    if (s < 45) return "just now";
    if (s < 3600) return Math.floor(s / 60) + "m ago";
    if (s < 86400) return Math.floor(s / 3600) + "h ago";
    if (s < 86400 * 7) return Math.floor(s / 86400) + "d ago";
    var opts = { month: "short", day: "numeric" };
    if (withTime) { opts.hour = "numeric"; opts.minute = "2-digit"; }
    return new Date(t).toLocaleString(undefined, opts);
  }
  // In a feed with data-clock (the Activity page), a row's time is the
  // viewer's clock time, to line it up with a fill or a log line; the exact
  // UTC time stays in its title. It never changes, so it is set once.
  var CLOCK = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
  PF.relTime = function (root) {
    $$(".feed-time[data-ts]", root).forEach(function (el) {
      var iso = el.getAttribute("data-ts");
      if (el.closest("[data-clock]")) {
        if (el.dataset.shown === iso) return;
        var d = new Date(iso); if (isNaN(d.getTime())) return;
        el.textContent = CLOCK.format(d); el.title = iso; el.dataset.shown = iso;
        return;
      }
      el.textContent = relTime(iso, !el.closest(".tbl"));   // table Time columns stay compact
      el.title = new Date(iso).toLocaleString();
    });
  };

  // Day headings over a feed with data-days follow the viewer's own day: the
  // server groups by UTC day (for a page without script), so an alert at
  // 02:00 local could sit under the day before. Keys are local dates.
  var DAY_FMT = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" });
  function dayKey(t) { var d = new Date(t); return d.getFullYear() + "-" + (d.getMonth() + 1) + "-" + d.getDate(); }
  function dayLabel(key) {
    var now = new Date();
    if (key === dayKey(now)) return "Today";
    if (key === dayKey(new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1))) return "Yesterday";
    var p = key.split("-");
    return DAY_FMT.format(new Date(+p[0], +p[1] - 1, +p[2]));
  }
  // "Today" turns into "Yesterday" at midnight.
  PF.dayLabels = function () {
    $$(".feed-day[data-key]").forEach(function (h) { var l = dayLabel(h.dataset.key); if (h.textContent !== l) h.textContent = l; });
  };

  // UTC moments rendered by the server (<time class="pf-local">) → the viewer's
  // own time with the UTC original in brackets: "7:00 AM (00:00 UTC)". A viewer
  // on UTC keeps the server's text.
  PF.localTimes = function (root) {
    $$("time.pf-local[datetime]", root).forEach(function (el) {
      var d = new Date(el.getAttribute("datetime"));
      if (isNaN(d.getTime())) return;
      var utc = el.getAttribute("data-utc") || el.textContent;
      el.setAttribute("data-utc", utc);
      el.title = d.toLocaleString();
      if (d.getTimezoneOffset() === 0) { el.textContent = utc; return; }
      // Local time in 12-hour form ("7:00 AM"); the UTC part stays 24-hour.
      var opts = { hour: "numeric", minute: "2-digit", hour12: true };
      var dated = el.hasAttribute("data-date");
      if (dated) { opts.month = "short"; opts.day = "numeric"; }
      // The bracket repeats the date only when UTC is on a different day.
      var sameDay = d.getUTCDate() === d.getDate();
      var utcOpts = { hour: "2-digit", minute: "2-digit", hourCycle: "h23", timeZone: "UTC" };
      if (dated && !sameDay) { utcOpts.month = "short"; utcOpts.day = "numeric"; }
      el.textContent = d.toLocaleString(undefined, opts) + " (" + d.toLocaleString(undefined, utcOpts) + " UTC)";
    });
  };

  // ── theme ───────────────────────────────────────────────────────────────
  function theme() { return document.documentElement.dataset.theme || "dark"; }
  function setTheme(t) { document.documentElement.dataset.theme = t; setPref("pf-theme", t); syncPrefSegs(); }
  function syncPrefSegs() {
    $$("#pref-theme button").forEach(function (b) { b.classList.toggle("selected", b.dataset.value === theme()); });
    var tm = pref("pf-toasts", "important");
    $$("#pref-toasts button").forEach(function (b) { b.classList.toggle("selected", b.dataset.value === tm); });
  }

  // ── toasts ──────────────────────────────────────────────────────────────
  // link (optional): { href, text }, shown after the body.
  // says (optional): the full text it reports. A bulk action's own error and
  // its live alert say the same text: the one already staying on screen is
  // kept and the other isn't shown (null), and a toast that stays replaces
  // one that would close anyway.
  function toast(title, body, tone, ttl, link, says) {
    var wrap = $("#pf-toasts"); if (!wrap) return null;
    if (says) {
      var same = $$(".toast", wrap).filter(function (t) { return t.dataset.says === says; });
      if (same.some(function (t) { return t.dataset.stays; })) return null;
      if (ttl === -1) same.forEach(function (t) { t.remove(); });
    }
    var el = document.createElement("div");
    if (says) el.dataset.says = says;
    el.className = "toast tone-" + (tone || "pos");
    el.innerHTML = '<span class="bar"></span><div><div class="t">' + esc(title) + "</div>" +
      (body || link ? '<div class="b">' + esc(body) + "</div>" : "") + "</div>" +
      '<button class="btn ghost icon x" aria-label="Dismiss"><svg class="i sm"><use href="#i-x"/></svg></button>';
    if (link) {
      var a = document.createElement("a");
      a.href = link.href; a.textContent = link.text;
      $(".b", el).append(body ? " " : "", a);
    }
    function dismiss() { el.classList.remove("show"); setTimeout(function () { el.remove(); }, 220); }
    el.onclick = dismiss;
    var stays = ttl === -1; // stays until dismissed
    if (stays) el.dataset.stays = "1";
    wrap.appendChild(el);
    // Past 4, the oldest toasts that close on their own make room, never the
    // newest one. One that stays (a problem the owner must see) leaves only
    // when dismissed, however many pile up: the stack scrolls instead.
    var closing = $$(".toast:not([data-stays])", wrap).filter(function (t) { return t !== el; });
    while (wrap.children.length > 4 && closing.length) closing.shift().remove();
    wrap.scrollTop = wrap.scrollHeight; // the newest in view
    requestAnimationFrame(function () { el.classList.add("show"); });
    if (!stays) setTimeout(dismiss, ttl || 6000);
    return el;
  }
  PF.toast = toast;

  // An alert's attention level comes from the server (Attention in src/types.rs):
  // action, heads_up, resolved or routine. Only the first two need the owner.
  var ATT_LABEL = { action: "Needs you", heads_up: "Heads-up", resolved: "Resolved", routine: "Routine" };
  var ATT_TOAST_TONE = { action: "err", heads_up: "caution", resolved: "pos", routine: "quiet" };
  // A payload or row without one (a page or server from before attention
  // levels) reads it from its level, so an error still toasts, counts and
  // filters as one.
  var ATT_FROM_LEVEL = { error: "action", warn: "heads_up", info: "routine" };
  function attentionFrom(level) { return ATT_FROM_LEVEL[level] || "routine"; }
  function withAttention(a) {
    return a.attention ? a : Object.assign({}, a, { attention: attentionFrom(a.level) });
  }
  function labelDot(dot, att) {
    var label = ATT_LABEL[att] || "";
    dot.setAttribute("role", "img"); dot.setAttribute("aria-label", label); dot.title = label;
  }
  function normaliseRows(root) {
    $$(".feed-row:not([data-att])", root).forEach(function (r) {
      var att = attentionFrom(r.dataset.level);
      r.dataset.att = att; r.classList.add("att-" + att);
      var dot = $(".dot", r); if (dot) labelDot(dot, att);
    });
  }
  function attDot(att) {
    var label = esc(ATT_LABEL[att] || "");
    return '<span class="dot" role="img" aria-label="' + label + '" title="' + label + '"></span>';
  }
  function needsOwner(a) { return a.attention === "action" || a.attention === "heads_up"; }
  function shouldToast(a) {
    var mode = pref("pf-toasts", "important");
    if (mode === "none") return false;
    if (mode === "all") return true;
    return needsOwner(a);
  }

  // ── live feed rows ──────────────────────────────────────────────────────
  function splitMsg(m) { var i = (m || "").indexOf("\n"); return i < 0 ? [m || "", ""] : [m.slice(0, i), m.slice(i + 1)]; }
  // The row templates/_feed_row.html renders, from a live alert. Its title
  // links to the market's page when the alert came with one ("href").
  var MARKET_HREF = "/markets/view?slug=";
  function feedRow(a) {
    var parts = splitMsg(a.message);
    var row = document.createElement("div");
    row.className = "feed-row " + a.level + " att-" + a.attention + " pf-rise";
    row.dataset.cat = a.category; row.dataset.level = a.level; row.dataset.att = a.attention;
    if (a.kind) row.dataset.kind = a.kind;
    if (a.market) row.dataset.market = a.market;
    if (a.outcome) row.dataset.outcome = a.outcome;
    if (a.price) row.dataset.price = a.price;
    row.innerHTML = attDot(a.attention) + '<span class="feed-cat tag">' + esc(a.category) + "</span>" +
      '<div><div class="feed-title"></div>' +
      (parts[1] ? '<div class="feed-body">' + esc(parts[1]) + "</div>" : "") + "</div>" +
      '<span class="feed-time"></span>';
    var title = $(".feed-title", row);
    if (typeof a.href === "string" && a.href.indexOf(MARKET_HREF) === 0) {
      var link = document.createElement("a");
      link.href = a.href; link.textContent = parts[0];
      title.appendChild(link);
    } else title.textContent = parts[0];
    var time = $(".feed-time", row);
    time.setAttribute("data-ts", a.ts); time.title = a.ts;
    return row;
  }
  function prependRow(feed, a) {
    var empty = $(".feed-empty", feed); if (empty) empty.remove();
    var row = feedRow(a), first = feed.firstElementChild;
    // Under the top heading when it is the row's own day, so the headings stay put.
    if (first && first.classList.contains("feed-day") && first.dataset.key === dayKey(Date.parse(a.ts))) first.after(row);
    else feed.insertBefore(row, first);
    var limit = parseInt(feed.dataset.limit || "0", 10);
    var over = limit ? $$(".feed-row", feed).slice(limit) : [];
    over.forEach(function (r) { r.remove(); });
    // Only the top can change, unless rows went off the bottom.
    syncFeed(feed, over.length === 0);
    return row;
  }

  // ── feed days and folds ─────────────────────────────────────────────────
  // A feed's rows come flat, newest first (server or live). syncFeed puts the
  // viewer's day headings over a data-days feed, then folds a data-fold one.
  // `top`: only a row was added at the top, so only the top is looked at.
  function syncFeed(feed, top) {
    if (feed.hasAttribute("data-days")) localDays(feed);
    if (feed.hasAttribute("data-fold")) foldFeed(feed, top);
    var more = $("#activity-more", feed); if (more) moreNote(feed, more);
  }
  function rowTime(row) { var t = $(".feed-time", row); return t ? Date.parse(t.getAttribute("data-ts")) : NaN; }
  function isRowish(el) { return el.classList.contains("feed-row") || el.classList.contains("feed-fold"); }
  // A heading before each row (or fold) that starts a new local day; any
  // other heading goes. One already in place is kept.
  function localDays(feed) {
    var last = null, kept = [];
    $$(":scope > .feed-row, :scope > .feed-fold", feed).forEach(function (el) {
      var key = dayKey(rowTime(el.classList.contains("feed-fold") ? $(".feed-row", el) : el));
      if (key === last) return;
      last = key;
      var h = el.previousElementSibling;
      if (!h || !h.classList.contains("feed-day") || h.dataset.key !== key) {
        h = document.createElement("div"); h.className = "feed-day"; h.dataset.key = key;
        feed.insertBefore(h, el);
      }
      var label = dayLabel(key); if (h.textContent !== label) h.textContent = label;
      kept.push(h);
    });
    $$(":scope > .feed-day", feed).forEach(function (h) { if (kept.indexOf(h) < 0) h.remove(); });
  }

  // A run of routine order alerts (placed, replaced, cancelled) about one
  // market and outcome, each within FOLD_GAP_MS of the next, shows as one
  // row that opens to every event in it. Anything else between them (a fill,
  // another market, a day heading) ends the run; a run of one stays a row.
  var FOLD_GAP_MS = 5 * 60 * 1000;
  function foldable(row) {
    var k = row.dataset.kind;
    return (k === "order_placed" || k === "order_cancelled") && row.dataset.att === "routine" && !!row.dataset.market;
  }
  function joins(newer, older) {
    return newer.dataset.market === older.dataset.market && (newer.dataset.outcome || "") === (older.dataset.outcome || "") &&
      Math.abs(rowTime(newer) - rowTime(older)) <= FOLD_GAP_MS;
  }
  function foldFeed(feed, top) {
    var scanned = [], want = [], run = null, rowish = 0;
    for (var i = 0; i < feed.children.length; i++) {
      var el = feed.children[i];
      // A new row at the top changes at most the run it starts or joins.
      if (top && rowish === 2 && isRowish(el)) break;
      scanned.push(el);
      if (!isRowish(el)) { run = null; want.push(el); continue; }
      rowish++;
      var rows = el.classList.contains("feed-fold") ? Array.prototype.slice.call(foldRows(el).children) : [el];
      rows.forEach(function (r) {
        if (run && foldable(r) && joins(run.rows[run.rows.length - 1], r)) { run.rows.push(r); return; }
        run = foldable(r) ? { rows: [r] } : null;
        want.push(run || r);
      });
    }
    var used = [];
    var nodes = want.map(function (w) {
      if (!w.rows) return w;
      if (w.rows.length === 1) return w.rows[0];
      // The fold that already holds one of them, so an open one stays open.
      var fold = null;
      w.rows.some(function (r) {
        var f = r.parentElement.classList.contains("feed-fold-rows") ? r.parentElement.parentElement : null;
        if (f && used.indexOf(f) < 0) fold = f;
        return !!fold;
      });
      fold = fold || newFold();
      used.push(fold);
      placeChildren(foldRows(fold), w.rows);
      foldHead(fold, w.rows);
      return fold;
    });
    // A fold no longer needed gives back, in place, the rows it still holds.
    scanned.forEach(function (el) {
      if (el.classList.contains("feed-fold") && used.indexOf(el) < 0) el.replaceWith.apply(el, Array.prototype.slice.call(foldRows(el).children));
    });
    placeChildren(feed, nodes);
  }
  function foldRows(fold) { return fold.lastElementChild; }
  // Make `nodes` the first children of `parent`, moving only what isn't in
  // place (a moved node loses focus).
  function placeChildren(parent, nodes) {
    for (var i = 0; i < nodes.length; i++) {
      if (parent.children[i] !== nodes[i]) parent.insertBefore(nodes[i], parent.children[i] || null);
    }
  }
  function newFold() {
    var fold = document.createElement("details");
    fold.className = "feed-fold att-routine";
    fold.innerHTML = '<summary class="feed-fold-head">' + attDot("routine") + '<span class="feed-cat tag"></span>' +
      '<div class="feed-title"></div><span class="feed-time"></span></summary><div class="feed-fold-rows"></div>';
    return fold;
  }
  // "Order moved ×18 · Yes 39→41¢ · <market>": the outcome, and the price
  // from the oldest to the newest priced event, when the rows carry them.
  function foldHead(fold, rows) {
    var head = fold.firstElementChild, newest = rows[0];
    var prices = rows.map(function (r) { return r.dataset.price; }).filter(Boolean);
    var range = !prices.length ? "" : (prices[prices.length - 1] === prices[0] ? prices[0] : prices[prices.length - 1] + "→" + prices[0]) + "¢";
    var said = $(".feed-title", newest).textContent, at = said.indexOf(" · ");
    var title = ["Order moved ×" + rows.length, [newest.dataset.outcome, range].filter(Boolean).join(" "), at < 0 ? "" : said.slice(at + 3)]
      .filter(Boolean).join(" · ");
    var t = $(".feed-title", head); if (t.textContent !== title) t.textContent = title;
    var cat = $(".feed-cat", head); if (cat.textContent !== newest.dataset.cat) cat.textContent = newest.dataset.cat;
    fold.dataset.cat = newest.dataset.cat;
    var ts = $(".feed-time", newest).getAttribute("data-ts"), time = $(".feed-time", head);
    if (time.getAttribute("data-ts") !== ts) { time.setAttribute("data-ts", ts); time.title = ts; delete time.dataset.shown; }
  }
  // The line under the Activity page's rows counts every row it shows, and
  // waits for the first one on an empty page.
  function moreNote(feed, more) {
    var n = $$(".feed-row", feed).length, note = $(".feed-more-note", more);
    var text = more.hasAttribute("data-more") ? "Showing the newest " + n + "." : "Showing all " + n + ". Nothing older in the log.";
    if (note && note.textContent !== text && !more.hasAttribute("data-failed")) note.textContent = text;
    if (more.hidden !== (n === 0)) more.hidden = n === 0;
  }
  // On a phone, what changes above the screen must not move what is being read.
  // Scroll anchoring sees to it in most places; Safari has none. So the page is
  // scrolled by as much as `seen()` (what the reading begins with) has moved,
  // which is nothing where the browser did it. Returns what to call after the
  // change; calling it again does no harm.
  function holdPlace(seen) {
    var was = seen().getBoundingClientRect().top;
    return function () {
      var now = seen(); if (!drawn(now)) return;
      var moved = now.getBoundingClientRect().top - was;
      if (moved) window.scrollBy(0, moved);
    };
  }
  function drawn(el) { return el.getClientRects().length > 0; }
  // What an element holds, as the page lays it out: a wrapper with
  // `display: contents` isn't there, only what is in it.
  function laidOut(el) {
    return Array.from(el.children).flatMap(function (c) { return getComputedStyle(c).display === "contents" ? laidOut(c) : [c]; });
  }
  // The first thing on the page below `foot`, the end of `part`, that reaches
  // below `line`. As drawn: a phone page can show its parts in another order
  // than they are written in. What is beside a part doesn't move with it, nor
  // does what the page's flow doesn't place (the bulk bar).
  function firstBelow(part, foot, line) {
    function top(el) { return el.getBoundingClientRect().top; }
    for (var el = part; !el.matches("main"); el = el.parentElement) {
      var below = laidOut(el.parentElement).filter(function (next) {
        return !next.contains(part) && drawn(next) && top(next) >= foot - 1 && next.getBoundingClientRect().bottom > line &&
          /static|relative/.test(getComputedStyle(next).position);
      });
      if (below.length) return below.reduce(function (a, b) { return top(b) < top(a) ? b : a; });
    }
    return null;
  }
  // A part that loads, fails, comes or goes while it is above the screen, or
  // has only its last few pixels (`edge`, the space between two parts) left.
  function initHoldPlace() {
    var strip = $("#status-strip"), edge = 12; if (!strip) return;
    var holds = new WeakMap();   // the request → what to call once its answer is in
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      var part = e.detail.target; if (!PHONE.matches || !part.closest("main")) return;
      // An empty part may not be drawn. It is for a moment, to learn its place.
      var empty = !drawn(part), display = part.style.display;
      if (empty) part.style.display = "block";
      var foot = part.getBoundingClientRect().bottom, line = strip.getBoundingClientRect().bottom;
      var next = drawn(part) && foot <= line + edge ? firstBelow(part, foot, line) : null;
      if (empty) part.style.display = display;
      if (next) holds.set(e.detail.xhr, holdPlace(function () { return next; }));
    });
    document.body.addEventListener("htmx:afterSwap", function (e) {
      var hold = holds.get(e.detail.xhr); if (hold) hold();
    });
  }
  // The same for a row that arrives in the feed being read.
  function holdActivityPlace() {
    var feed = $("#activity-feed"), line = $("#status-strip");
    if (!feed || !line || !PHONE.matches || CSS.supports("overflow-anchor", "auto")) return function () {};
    line = line.getBoundingClientRect().bottom;
    if (feed.getBoundingClientRect().top >= line) return function () {};   // its first row is in view
    var day = $(".feed-day:not([hidden])", feed); if (day) line += day.getBoundingClientRect().height;   // one sticks there, over the rows
    // Rows in a closed fold are not drawn, but still have a place under its line.
    var seen = $$(".feed-fold-head, .feed-row:not(.feed-fold:not([open]) *)", feed).filter(function (r) { return r.getBoundingClientRect().bottom > line; });
    // The first one in full view: a new row can go in right under one that is half covered.
    var read = seen.find(function (r) { return r.getBoundingClientRect().top >= line - 1; }) || seen[0];
    if (!read) return function () {};
    return holdPlace(function () {
      // It may have gone into a closed fold: then the fold's line is in its place.
      var fold = read.closest(".feed-fold:not([open])");
      return fold ? fold.firstElementChild : read;
    });
  }
  function prependFeeds(a) {
    var hold = holdActivityPlace();
    $$(".pf-feed").forEach(function (feed) {
      if (feed.closest("#pf-bell-pop")) return;   // the bell's lists take theirs in bellTake
      prependRow(feed, a);
    });
    bellTake(a);
    applyActivityFilter();
    PF.relTime();
    hold();
  }

  // ── live events (one SSE stream: alerts + state changes) ───────────────
  var stateTimer = null, eventsEs = null, heldAlerts = null;
  // A row with the same timestamp in any feed means "already here". Rows past
  // a feed's limit, or in the bell's lists once it closes, are gone, so this
  // is best-effort.
  function alertShown(ts) {
    // Not the bell's lists: they hold their own copies (bellTake), and a row
    // there must not keep an alert from the page's feeds or its toast.
    return $$(".pf-feed .feed-time[data-ts]").some(function (el) {
      return el.getAttribute("data-ts") === ts && !el.closest("#pf-bell-pop");
    });
  }
  function showAlert(alert, live) {
    if (alertShown(alert.ts)) return;
    var a = withAttention(alert), parts = splitMsg(a.message);
    if (live && shouldToast(a)) {
      // Something the owner must act on stays until dismissed.
      var el = toast(parts[0], parts[1], ATT_TOAST_TONE[a.attention], a.attention === "action" ? -1 : 6000, null, a.message);
      // The row's shape too, so the bar's colour isn't the only signal.
      if (el) { el.classList.add("att-" + a.attention); $(".t", el).insertAdjacentHTML("afterbegin", attDot(a.attention)); }
    }
    prependFeeds(a);
  }
  function connectEvents() {
    if (eventsEs || !window.EventSource || !$("#status-strip")) return;
    var es = (eventsEs = new EventSource("/events"));
    es.addEventListener("alert", function (e) {
      var a; try { a = JSON.parse(e.data); } catch (_) { return; }
      if (heldAlerts) heldAlerts.push(a); else showAlert(a, true);
    });
    es.addEventListener("bell", function (e) {
      var d; try { d = JSON.parse(e.data); } catch (_) { return; }
      bellUpdate(d);
    });
    es.addEventListener("open", bellStreamOpened);
    es.addEventListener("state", function () {
      // Coalesce bursts (a replace = cancel + place) into one refresh.
      clearTimeout(stateTimer);
      stateTimer = setTimeout(function () { if (window.htmx) htmx.trigger(document.body, "pf:state"); }, 250);
    });
  }
  function disconnectEvents() { if (eventsEs) { eventsEs.close(); eventsEs = null; } }

  // Alerts sent while the tab was hidden never reached it: its stream was
  // closed and /events has no replay. On return they are read back from the
  // alert log (/activity/recent, the newest 100) and go to the feeds as if
  // they had arrived live, without toasts (they are not new now). The bell
  // needs nothing: the reopened stream's first event is its state.
  // Alerts the reopened stream delivers meanwhile wait, so none shows twice
  // and the feeds stay in order. The cutoff is in server time (the Date
  // header, whole seconds) and reaches back a little further; rows the tab
  // already has are skipped. The log is read once the reopened stream is open
  // (the server subscribes before it answers), so an alert can't fall between
  // the two. Live alerts are held until the catch-up ends, so it gets a time
  // limit: after STREAM_OPEN_WAIT_MS the log is read even if the stream hasn't
  // opened, and then an alert can fall in the gap.
  var CATCH_UP_SLACK_MS = 3000, CATCH_UP_TIMEOUT_MS = 10000, STREAM_OPEN_WAIT_MS = 5000;
  // How many alerts the Activity page loads (FEED_LIMIT in src/web/activity.rs).
  var ACTIVITY_PAGE_ROWS = 300;
  function whenOpen(es, ms) {
    return new Promise(function (resolve) {
      if (es.readyState === EventSource.OPEN) { resolve(); return; }
      var timer = setTimeout(done, ms);
      function done() { clearTimeout(timer); es.removeEventListener("open", done); resolve(); }
      es.addEventListener("open", done);
    });
  }
  function rowAlert(row) {
    var title = $(".feed-title", row), body = $(".feed-body", row), link = $("a", title), d = row.dataset;
    return {
      level: d.level, attention: d.att, category: d.cat,
      message: title.textContent + (body ? "\n" + body.textContent : ""),
      ts: $(".feed-time", row).getAttribute("data-ts"),
      kind: d.kind, market: d.market, outcome: d.outcome, price: d.price, href: link ? link.getAttribute("href") : null
    };
  }
  function catchUpAlerts(es, since) {
    var held = (heldAlerts = []);
    whenOpen(es, STREAM_OPEN_WAIT_MS).then(function () {
      return fetchFragmentResponse("/activity/recent", AbortSignal.timeout(CATCH_UP_TIMEOUT_MS));
    }).then(function (r) {
      var serverNow = Date.parse(r.headers.get("Date") || "");
      if (!r.ok || isNaN(serverNow)) throw new Error("alert log unavailable");
      var cutoff = serverNow - (Date.now() - since) - CATCH_UP_SLACK_MS;
      return r.text().then(function (html) {
        var doc = new DOMParser().parseFromString(html, "text/html");
        normaliseRows(doc);
        var logged = $$(".feed-row", doc).map(rowAlert);
        logged
          // Ones the stream already brought are shown from there, as live alerts.
          .filter(function (a) { return Date.parse(a.ts) > cutoff && !held.some(function (h) { return h.ts === a.ts; }); })
          .reverse()   // the log is newest first; feeds take them oldest first
          .forEach(function (a) { showAlert(a, false); });
        // The read doesn't reach back to the cutoff: older missed ones didn't
        // fit (it is capped at 100) or were rotated out of the log file.
        // An empty log has nothing to miss. The Activity page reloads its
        // feed instead; only if that fails, or on any other page, it says so.
        // While an earlier hole is still open, it reloads either way.
        var oldest = logged[logged.length - 1], feed = $("#activity-feed");
        var short = !!oldest && Date.parse(oldest.ts) > cutoff;
        if (short && feed) feedHole = true;
        if (!short && !(feed && feedHole)) return;
        return (feed ? refreshActivityFeed(feed, held) : Promise.reject(new Error("no feed to refresh"))).catch(function (e) {
          if (e.message === "session ended") throw e;
          toast("Some alerts may be missing", "Not every alert sent while this tab was in the background could be loaded here.", "caution", -1,
            { href: "/activity", text: "Open Activity to see up to " + ACTIVITY_PAGE_ROWS + " recent ones." });
        });
      });
    }).catch(function (e) {
      if (e.message !== "session ended") toast("Couldn't load the alerts you missed", "Alerts sent while this tab was in the background may be missing. Reload the page to see them.", "caution", -1);
    }).then(function () {
      if (heldAlerts === held) heldAlerts = null;   // otherwise a later catch-up owns the buffer
      held.forEach(function (a) { showAlert(a, true); });
    });
  }
  // A catch-up that couldn't reach back far enough would leave a hole in the
  // Activity feed (and a line under it claiming a whole list): its rows are
  // replaced by a fresh first page, so everything older is one Load older
  // away. Rows of alerts the stream brought meanwhile (`held`) are left out:
  // they are shown from there, once, with their toasts. Replacing, never
  // adding, and only the latest of overlapping refreshes lands (a superseded
  // one counts as done, answer or failure: the later one owns the page).
  // `feedHole`: from a catch-up that couldn't reach back until a refresh has
  // replaced the feed. Every catch-up meanwhile refreshes too, so a late
  // answer from an earlier one never lands over newer rows.
  var feedRefreshes = 0, feedHole = false;
  function refreshActivityFeed(feed, held) {
    var mine = ++feedRefreshes;
    return fetchFragmentResponse("/activity", AbortSignal.timeout(CATCH_UP_TIMEOUT_MS)).then(function (r) {
      if (!r.ok) throw new Error("activity page unavailable");
      return r.text();
    }).catch(function (e) {
      if (mine !== feedRefreshes && e.message !== "session ended") return null;
      throw e;
    }).then(function (html) {
      if (mine !== feedRefreshes || html === null) return;
      var fresh = $("#activity-feed", new DOMParser().parseFromString(html, "text/html"));
      if (!fresh) throw new Error("activity page unavailable");
      $$(".feed-row", fresh).forEach(function (row) {
        var ts = $(".feed-time", row).getAttribute("data-ts");
        if (held.some(function (h) { return h.ts === ts; })) row.remove();
      });
      feed.replaceChildren.apply(feed, Array.prototype.slice.call(fresh.childNodes));
      feedHole = false;
      if (window.htmx) htmx.process(feed);   // Load older is an hx- button
      normaliseRows(feed);
      syncFeed(feed, false);
      PF.relTime(feed);
      applyActivityFilter();
    });
  }

  // ── live streams only while the tab is visible ──────────────────────────
  // Over plain http a browser allows 6 connections per host, and an open
  // stream holds one for as long as it lives: three market tabs (two streams
  // each) would leave none for page loads or button clicks. A hidden tab
  // closes its streams; when shown again it reopens them and refreshes what
  // may have changed meanwhile.
  var streamsOff = false, hiddenAt = 0;
  function suspendStreams() {
    if (streamsOff) return;
    streamsOff = true;
    hiddenAt = Date.now();
    clearTimeout(stateTimer);
    disconnectEvents();
    if (MV) {
      mvClearBookPointers();
      MV.pendingBook = null;
      mvDisconnect();
    }
  }
  function resumeStreams() {
    if (!streamsOff || document.visibilityState === "hidden") return;
    streamsOff = false;
    connectEvents();
    if (eventsEs) catchUpAlerts(eventsEs, hiddenAt);
    refreshOnReturn();
    if (MV) { mvFetchBook(); mvConnect(); }
  }
  function initStreams() {
    document.addEventListener("visibilitychange", function () { if (document.visibilityState === "hidden") suspendStreams(); else resumeStreams(); });
    window.addEventListener("pagehide", suspendStreams);
    window.addEventListener("pageshow", resumeStreams);   // back from the back/forward cache
    if (document.visibilityState === "hidden") { streamsOff = true; hiddenAt = Date.now(); return; }   // opened in a background tab
    connectEvents();
    if (MV) mvConnect();
  }

  // ── bell: the Alerts popover ────────────────────────────────────────────
  // The server owns the bell (Bell in src/web/state.rs): the "seen" marker
  // shared by every device, and the alerts that need the owner. Every
  // /events stream opens with its state and sends it again on each change
  // ("bell": {seen, count}); the page shows the latest and adds nothing up.
  // Alerts are marked seen only when the owner looks: when the lists the
  // owner opened finish loading, and when the popover closes while loaded,
  // up to the newest row of Needs you. That list comes from the bell itself,
  // the same alerts it counts; All comes from the log and can hold one the
  // bell hasn't taken yet. A popover left open, or reloaded after a dropped
  // stream, marks nothing, so other devices keep counting what comes in. It
  // never reopens by itself after navigation.
  var BELL_TIMEOUT_MS = 15000, NEVER_SEEN_WINDOW_MS = 24 * 3600 * 1000;
  var bellState = null;      // the latest "bell" event: { seen: ms or null, count }
  var bellLoad = null;       // the open popover's load in flight
  var bellLoaded = false;    // the open popover shows its lists
  var bellHeld = [];         // live alerts that came while its lists loaded
  var bellCut = null;        // rows after this (ms) are new: the marker as the popover opened
  var bellTab = "needs";
  var seenPosted = 0;        // a mark posted and not yet echoed (ms)
  var seenWait = null;       // ends that state if no echo comes
  var SEEN_ECHO_MS = 3000;
  var eventsOpened = false;
  function bellPop() { return $("#pf-bell-pop"); }
  function bellIsOpen() { var p = bellPop(); return !!p && !p.hidden; }
  function capCount(n) { return n > 99 ? "99+" : String(n); }
  // Hidden until the first "bell" event, while the open popover shows its
  // lists, and while a mark is posted but not yet echoed; else the server's count.
  function renderBadge() {
    var badge = $("#pf-bell-count"), btn = $("#pf-bell"); if (!badge || !btn) return;
    var echoed = !seenPosted || (bellState && bellState.seen !== null && bellState.seen >= seenPosted);
    var n = bellState && !bellLoaded && echoed ? bellState.count : 0;
    badge.textContent = capCount(n);
    badge.hidden = n === 0;
    var label = n === 0 ? "Alerts" : n + (n === 1 ? " alert needs" : " alerts need") + " attention";
    btn.setAttribute("aria-label", label); btn.title = label;
  }
  function bellUpdate(d) {
    var seen = d.seen == null ? null : Date.parse(d.seen);
    if (typeof d.count !== "number" || (seen !== null && isNaN(seen))) return;
    bellState = { seen: seen, count: d.count };
    if (seenPosted && seen !== null && seen >= seenPosted) endPosted();
    if (bellIsOpen() && bellCut === null) {
      bellCut = cutOf(bellState);
      if (bellLoaded) markNewRows();
    }
    renderBadge();
  }
  function cutOf(state) { return state.seen !== null ? state.seen : Date.now() - NEVER_SEEN_WINDOW_MS; }
  // Up to `ts` (an alert's own time, from the server) is seen. keepalive: a
  // close that navigates away still sends it.
  function markSeen(ts) {
    var t = Date.parse(ts); if (isNaN(t)) return;
    if (bellState && bellState.seen !== null && t <= bellState.seen) return;
    if (t <= seenPosted) return;
    var csrf = $('form[action="/logout"] input[name="csrf"]'); if (!csrf) return;
    endPosted();
    seenPosted = t;
    fetch("/alerts/seen", { method: "POST", body: new URLSearchParams({ csrf: csrf.value, ts: ts }), keepalive: true, signal: AbortSignal.timeout(BELL_TIMEOUT_MS) })
      .then(function (r) {
        if (r.status !== 204) throw new Error("seen " + r.status);
        // Saved, but the echo may never match (the server's clock clamped
        // the time): the badge must not stay hidden for good.
        if (seenPosted === t) seenWait = setTimeout(function () { endPosted(); renderBadge(); }, SEEN_ECHO_MS);
      })
      // Not saved: the badge shows the server's count again.
      .catch(function () { if (seenPosted === t) { endPosted(); renderBadge(); } });
  }
  function endPosted() { clearTimeout(seenWait); seenWait = null; seenPosted = 0; }
  // A row that needs the owner and came after the marker as the popover opened.
  function markIfNew(row) {
    if (bellCut === null) return;
    var att = row.dataset.att, time = $(".feed-time", row);
    var t = time ? Date.parse(time.getAttribute("data-ts")) : NaN;
    if ((att === "action" || att === "heads_up") && t > bellCut) row.classList.add("unseen");
  }
  function markNewRows() {
    $$(".feed-row", bellPop()).forEach(markIfNew);
    showNeedsCount($$(".feed-row.unseen", $("#pf-bell-needs")).length);
  }
  function showNeedsCount(n) {
    var el = $("#pf-bell-needs-count"); if (!el) return;
    el.textContent = capCount(n); el.hidden = n === 0;
    var sr = document.createElement("span"); sr.className = "sr-only"; sr.textContent = " new";
    el.appendChild(sr);
  }
  // A live alert for the open popover: inserted into each list that doesn't
  // show it yet (Needs you takes only alerts that need the owner), or held
  // while the lists load. Nothing is marked seen until the owner closes it.
  function bellTake(a) {
    if (!bellIsOpen()) return;
    if (!bellLoaded) { if (bellLoad) bellHeld.push(a); return; }
    $$(".pf-feed", bellPop()).forEach(function (feed) {
      if (feed.dataset.only === "needs" && !needsOwner(a)) return;
      if ($$(".feed-time[data-ts]", feed).some(function (el) { return el.getAttribute("data-ts") === a.ts; })) return;
      markIfNew(prependRow(feed, a));
    });
    showNeedsCount($$(".feed-row.unseen", $("#pf-bell-needs")).length);
  }
  function newestNeeds() {
    var newest = "", best = -Infinity;
    $$(".feed-time[data-ts]", $("#pf-bell-needs")).forEach(function (el) {
      var ts = el.getAttribute("data-ts"), t = Date.parse(ts);
      if (t > best) { best = t; newest = ts; }
    });
    return newest;
  }
  function selectBellTab(tab, focus) {
    var pop = bellPop(); bellTab = tab;
    $$("[data-bell-tab]", pop).forEach(function (b) {
      var on = b.dataset.bellTab === tab;
      b.setAttribute("aria-selected", on ? "true" : "false"); b.tabIndex = on ? 0 : -1;
      document.getElementById(b.getAttribute("aria-controls")).hidden = !on;
      if (on && focus) b.focus();
    });
    $(".bell-body", pop).scrollTop = 0;
  }
  function bellLists(templateId) {
    [$("#pf-bell-needs"), $("#pf-bell-all")].forEach(function (f) { f.replaceChildren($("#" + templateId).content.cloneNode(true)); });
  }
  // `mark`: the owner asked for these lists (open, Retry), so what they show
  // is seen once loaded; a reload on its own (stream reopened) is not.
  function loadBell(mark) {
    var pop = bellPop(), needs = $("#pf-bell-needs"), all = $("#pf-bell-all");
    if (bellLoad) bellLoad.abort();
    var ctl = new AbortController(), timer = setTimeout(function () { ctl.abort(); }, BELL_TIMEOUT_MS);
    var load = (bellLoad = { abort: function () { clearTimeout(timer); ctl.abort(); } });
    bellLoaded = false; bellHeld = [];
    bellLists("pf-bell-loading");
    renderBadge();
    function list(url) {
      return fetchFragmentResponse(url, ctl.signal).then(function (r) {
        if (!r.ok) throw new Error(url + " " + r.status);
        return r.text();
      });
    }
    Promise.all([list("/activity/recent?only=needs"), list("/activity/recent")]).then(function (html) {
      if (bellLoad !== load) return;   // closed or reloaded meanwhile
      clearTimeout(timer); bellLoad = null;
      needs.innerHTML = html[0]; all.innerHTML = html[1];
      normaliseRows(needs); normaliseRows(all);
      syncFeed(needs, false); syncFeed(all, false);
      bellLoaded = true;
      var held = bellHeld; bellHeld = [];
      held.forEach(bellTake);
      markNewRows();
      PF.relTime(pop);
      renderBadge();
      if (mark) markSeen(newestNeeds());
    }).catch(function (e) {
      if (bellLoad !== load) return;
      bellLoad = null; bellHeld = [];
      load.abort();   // the other request too
      if (e && e.message === "session ended") return;
      bellLists("pf-bell-failed");
    });
  }
  // Under the bell, its right edge on the bell's.
  function placeBell() {
    var pop = bellPop(), r = $("#pf-bell").getBoundingClientRect();
    pop.style.top = Math.round(r.bottom + 6) + "px";
    pop.style.right = Math.max(8, Math.round(document.documentElement.clientWidth - r.right)) + "px";
  }
  function openBell() {
    var pop = bellPop(), btn = $("#pf-bell");
    drawerClose();
    placeBell();
    pop.hidden = false;
    btn.setAttribute("aria-expanded", "true"); btn.classList.add("active");
    bellCut = bellState ? cutOf(bellState) : null;
    showNeedsCount(bellState ? bellState.count : 0);
    selectBellTab(!bellState || bellState.count > 0 ? "needs" : "all", true);
    loadBell(true);
  }
  // Every way of closing it (Esc, outside click, X, the bell, leaving the
  // page, the drawer or the confirm dialog opening) marks what it showed.
  function closeBell(returnFocus) {
    var pop = bellPop(), btn = $("#pf-bell"); if (!pop || pop.hidden) return;
    if (bellLoaded) markSeen(newestNeeds());
    var load = bellLoad; bellLoad = null;
    if (load) load.abort();
    bellLoaded = false; bellHeld = []; bellCut = null;
    pop.hidden = true; sheetGone();
    $$(".pf-feed", pop).forEach(function (f) { f.replaceChildren(); });
    btn.setAttribute("aria-expanded", "false"); btn.classList.remove("active");
    renderBadge();
    if (returnFocus) btn.focus({ preventScroll: true });
  }
  // A stream (re)opened: alerts may have been missed meanwhile, so an open
  // popover reads its lists again. Its first event is the bell's state.
  function bellStreamOpened() {
    if (eventsOpened && bellIsOpen()) loadBell(false);
    eventsOpened = true;
  }
  function initBell() {
    var pop = bellPop(), btn = $("#pf-bell"); if (!pop || !btn) return;
    try { localStorage.removeItem("pf-win"); } catch (e) {}   // the old floating window's saved place
    btn.addEventListener("click", function () { if (bellIsOpen()) closeBell(true); else openBell(); });
    $("#pf-bell-x").addEventListener("click", function () { closeBell(true); });
    pop.addEventListener("click", function (e) {
      var tab = e.target.closest("[data-bell-tab]");
      if (tab) { selectBellTab(tab.dataset.bellTab, false); return; }
      if (e.target.closest("[data-bell-retry]")) { $('[data-bell-tab="' + bellTab + '"]', pop).focus(); loadBell(true); }
    });
    $(".bell-tabs", pop).addEventListener("keydown", function (e) {
      if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      e.preventDefault();
      selectBellTab(bellTab === "needs" ? "all" : "needs", true);
    });
    document.addEventListener("pointerdown", function (e) {
      // Below 1024 px the list is a sheet over a dimmed page, and closing it
      // on the press would hand the tap's click to whatever is under the
      // finger: there it closes on the click instead (initPhoneShell).
      if (PHONE.matches) return;
      if (bellIsOpen() && !pop.contains(e.target) && !btn.contains(e.target)) closeBell(true);
    });
    document.addEventListener("keydown", function (e) {
      var modal = $("#pf-modal");
      if (e.key === "Escape" && bellIsOpen() && !(modal && !modal.hidden)) closeBell(true);
    });
    // Back from the back/forward cache must not bring the page back with it open.
    window.addEventListener("pagehide", function () { closeBell(false); });
    window.addEventListener("resize", function () { if (bellIsOpen()) placeBell(); });
  }

  // ── Taps on what a tap has just brought under the finger (phones) ───────
  // On a phone a sheet or the bulk bar comes up right where the finger is, and
  // leaves the table there when it goes: the rest of a double tap would press
  // an action nobody has read yet. So for this long after that, what is there
  // takes no press a pointer made. One from the keyboard or an accessibility
  // tool has detail 0 and always counts. Its own time decides, on the same clock
  // as performance.now(): a slow phone can handle it long after it was made.
  var SETTLE_MS = 500;
  function clickTooSoon(e, shownAt) { return e.detail > 0 && e.timeStamp - shownAt < SETTLE_MS; }
  function tapTooSoon(e, shownAt) { return PHONE.matches && clickTooSoon(e, shownAt); }
  function dropTap(e) { e.preventDefault(); e.stopPropagation(); }
  // A sheet's way out (Cancel, its X, the dimmed page) lies over the tab bar or
  // the page's own buttons. After a tap has closed a sheet, one on the same spot
  // is the rest of a double tap; one anywhere else is new, and counts. A sheet
  // that goes by itself (an answer came in, its row is gone) leaves the page
  // under a tap that was meant for the sheet: then none counts, wherever it is.
  var SAME_SPOT_PX = 48, BY_PRESS_MS = 100;
  var lastPress = { at: -SETTLE_MS }, sheetGoneAt = -SETTLE_MS, sheetGoneBy = null;
  // how: "press" where only a press closes it (its event can come late), "itself"
  // where none does (the last press may just have opened it). Else, if a press
  // was just now, it was that.
  function sheetGone(how) {
    sheetGoneAt = performance.now();
    var byPress = how === "press" || (how !== "itself" && sheetGoneAt - lastPress.at < BY_PRESS_MS);
    sheetGoneBy = byPress ? lastPress : null;
  }
  function sameSpot(e, press) { return Math.hypot(e.clientX - press.x, e.clientY - press.y) < SAME_SPOT_PX; }
  function pressed(x, y) { lastPress = { at: performance.now(), x: x, y: y }; }
  function dropTapAfterSheet(e) {
    if (tapTooSoon(e, sheetGoneAt) && (!sheetGoneBy || sameSpot(e, sheetGoneBy))) dropTap(e);
    else if (e.detail > 0) pressed(e.clientX, e.clientY);
  }
  document.addEventListener("mousedown", dropTapAfterSheet, true);
  document.addEventListener("keydown", function () { pressed(Infinity, Infinity); }, true);   // Esc: no spot to tap again
  document.addEventListener("click", dropTapAfterSheet, true);
  // A page's bulk bar once it has appeared, and the table (`panel`) once the
  // bar has gone, its tick boxes aside: they only select.
  function guardBulkBar(bar, panel) {
    var shownAt = -SETTLE_MS, goneAt = -SETTLE_MS, wasHidden = bar.hidden;
    var ticks = ".bulk-pick, .bulk-all, .bulk-heading label";
    // initBulk writes `hidden` on every refresh of the table, changed or not.
    new MutationObserver(function () {
      if (bar.hidden === wasHidden) return;
      wasHidden = bar.hidden;
      if (wasHidden) goneAt = performance.now(); else shownAt = performance.now();
    }).observe(bar, { attributes: true, attributeFilter: ["hidden"] });
    document.addEventListener("click", function (e) {
      var el = e.target;
      if (bar.contains(el) ? tapTooSoon(e, shownAt) : panel.contains(el) && !el.matches(ticks) && tapTooSoon(e, goneAt)) dropTap(e);
    }, true);
  }

  // ── confirm modal (replaces window.confirm for hx-confirm) ─────────────
  function initModal() {
    var m = $("#pf-modal"); if (!m) return;
    var pending = null, ok = $("#pf-modal-ok"), openedAt = 0;
    // Back to the button that opened it (it's still on the page: swaps of its
    // panel are held while the dialog is open).
    function close() { var back = pending && pending.elt; m.hidden = true; sheetGone(); pending = null; if (back && back.isConnected) back.focus(); }
    document.addEventListener("htmx:confirm", function (e) {
      if (!e.detail.question) return;
      e.preventDefault();
      closeBell(false);   // one Esc must not close both
      $("#pf-modal-q").textContent = e.detail.question;
      // The action's own name ("Remove") on the button; Cancel has focus, so
      // Enter or Space never confirms by accident.
      ok.textContent = (e.detail.elt && e.detail.elt.getAttribute("data-confirm-label")) || "Confirm";
      pending = e.detail; m.hidden = false; $("#pf-modal-cancel").focus();
      openedAt = performance.now();
    });
    // On a phone the dialog is a sheet at the foot of the screen, often right
    // under the button that opened it: the rest of a double tap must not press
    // its action or close it (as in the drawer and the close-out dialog).
    function dropDoubleTapRest(e) { if (tapTooSoon(e, openedAt)) dropTap(e); }
    m.addEventListener("mousedown", dropDoubleTapRest, true);
    m.addEventListener("click", dropDoubleTapRest, true);
    // Keep the table behind the dialog stable: a row opener must stay in the
    // DOM for Confirm to work, and bulk confirmation must match its selection.
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      var target = e.detail.target;
      if (pending && target && (target === pending.target || target.contains(pending.elt))) e.detail.shouldSwap = false;
    });
    ok.onclick = function () {
      if (!pending) return;
      var d = pending; pending = null; m.hidden = true; sheetGone();
      // The row may disappear with the response: park focus on its panel.
      var home = d.elt.closest("[tabindex='-1']") || d.target.closest("[tabindex='-1']");
      if (home) home.focus({ preventScroll: true });
      d.issueRequest(true);
    };
    $("#pf-modal-cancel").onclick = close;
    m.addEventListener("click", function (e) { if (e.target === m) close(); });
    document.addEventListener("keydown", function (e) {
      if (m.hidden) return;
      if (e.key === "Escape") { close(); return; }
      if (e.key === "Tab") trapTab(e, m);
    });
  }

  // Keep Tab / Shift+Tab inside an open dialog or drawer.
  function trapTab(e, box) {
    var f = $$("a[href], button:not([disabled]), input:not([disabled]):not([type=hidden]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])", box)
      .filter(function (el) { return el.offsetParent !== null; });
    if (!f.length) { e.preventDefault(); return; }
    var first = f[0], last = f[f.length - 1];
    if (!box.contains(document.activeElement)) { e.preventDefault(); first.focus(); }
    else if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
    else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
  }

  // ── drawer (edit leg, Discord alerts) ───────────────────────────────────
  // The closed drawer is inert (no Tab stops, no Enter-submit of its hidden
  // form). A button outside it that loads into it (an opener) slides it open
  // on the click, with a placeholder (#pf-drawer-loading) until the answer
  // lands; then its first field takes focus. A form inside it swaps in its
  // answer without the placeholder. Every way of closing it returns focus to
  // the opener (found by id, as the table may have refreshed meanwhile).
  var drawerOpener = null;
  // The opener's request in flight; only its answer may fill the drawer.
  // Closing, or another opener, aborts it: its late answer never shows, and
  // htmx would hold a new click on the same button until that answer ended.
  var drawerLoad = null;
  // A hung connection shows the error instead of the placeholder for good.
  var DRAWER_LOAD_TIMEOUT_MS = 15000;
  // When it last opened, and how long the rest of a double-click on its
  // opener is ignored inside it.
  var drawerOpenedAt = 0, DRAWER_DOUBLE_CLICK_MS = 400;
  function drawerIsOpen() { var d = $("#pf-drawer"); return !!d && d.classList.contains("open"); }
  function isDrawerOpener(detail) {
    var d = $("#pf-drawer");
    return !!(d && detail.target === d && detail.elt && !d.contains(detail.elt));
  }
  function drawerShow() {
    closeBell(false);   // the drawer takes the focus
    var d = $("#pf-drawer"); $("#pf-drawer-scrim").hidden = false;
    d.removeAttribute("inert"); d.setAttribute("aria-hidden", "false");
    d.classList.add("open");
    drawerOpenedAt = performance.now();
  }
  // A form's answer (HX-Trigger: {"pf-saved": "…"}) closes the drawer only
  // while that form is still in it; the toast and refresh always happen.
  function drawerSaved(e) {
    if ($("#pf-drawer").contains(e.target)) drawerClose();
    toast((e.detail && e.detail.value) || "Saved", "", "info", 3000);
    if (window.htmx) htmx.trigger(document.body, "pf:state");
  }
  function drawerFill(templateId) {
    var d = $("#pf-drawer");
    // A removed form may still have a save in flight. Its answer then lands on
    // the detached form and never bubbles to the body, so it listens itself.
    $$("form", d).forEach(function (f) { f.addEventListener("pf-saved", drawerSaved, { once: true }); });
    d.replaceChildren($("#" + templateId).content.cloneNode(true));
    $("[data-action='drawer-close']", d).focus({ preventScroll: true });
  }
  function drawerLoading(xhr) {
    var stale = drawerLoad; drawerLoad = xhr;
    if (stale) stale.abort();
    var d = $("#pf-drawer");
    d.setAttribute("aria-busy", "true");
    drawerShow();
    drawerFill("pf-drawer-loading");
    xhr.addEventListener("loadend", function () {
      if (drawerLoad !== xhr) return;
      drawerLoad = null;
      // Still the placeholder: an error status, a timeout or no connection.
      if (d.getAttribute("aria-busy") !== "true") return;
      d.removeAttribute("aria-busy");
      drawerFill("pf-drawer-failed");
    });
  }
  // Content landed (only ever into the open drawer, see the beforeSwap
  // guard). Its first field takes focus on the next frame, after htmx has
  // finished restoring focus for the swap.
  function drawerLoaded() {
    var d = $("#pf-drawer");
    d.removeAttribute("aria-busy");
    requestAnimationFrame(function () {
      if (!drawerIsOpen()) return;
      var f = $("[data-autofocus]", d) || $("input:not([type=hidden])", d);
      if (f) {
        f.focus({ preventScroll: true });
        if (f.id === "e-size") f.select();
      }
    });
  }
  function drawerClose() {
    var d = $("#pf-drawer"); if (!d || !drawerIsOpen()) return;
    var load = drawerLoad; drawerLoad = null;
    if (load) load.abort();
    d.removeAttribute("aria-busy");
    d.classList.remove("open"); d.setAttribute("aria-hidden", "true"); d.setAttribute("inert", "");
    sheetGone();
    $("#pf-drawer-scrim").hidden = true;
    var back = drawerOpener && document.getElementById(drawerOpener); drawerOpener = null;
    if (!back) return;
    // On a phone a market's bell is drawn only in its sheet, closed by now
    // (initFarmsPhone): the button that opens the sheet stands in for it.
    var cell = back.getClientRects().length ? null : back.closest("td.mkt");
    (cell ? $(".mkt-more", cell) : back).focus();
  }
  function initDrawer() {
    if (!$("#pf-drawer")) return;
    // The second click of a double-click on an opener lands on the scrim the
    // first one showed: it must not close the drawer straight away.
    $("#pf-drawer-scrim").addEventListener("click", function (e) { if (e.detail <= 1) drawerClose(); });
    // Row Edit buttons sit under the drawer, so that second click can land on
    // a field in it. Its mousedown would focus the field and its click would
    // toggle a checkbox or label: both are dropped.
    function dropDoubleClickRest(e) {
      if (e.detail > 1 && performance.now() - drawerOpenedAt < DRAWER_DOUBLE_CLICK_MS) { e.preventDefault(); e.stopPropagation(); }
    }
    $("#pf-drawer").addEventListener("mousedown", dropDoubleClickRest, true);
    $("#pf-drawer").addEventListener("click", dropDoubleClickRest, true);
    document.addEventListener("keydown", function (e) {
      var modal = $("#pf-modal");
      if (!drawerIsOpen() || (modal && !modal.hidden)) return;   // the dialog handles its own keys
      if (e.key === "Escape") drawerClose();
      else if (e.key === "Tab") trapTab(e, $("#pf-drawer"));
    });
    document.body.addEventListener("htmx:configRequest", function (e) {
      if (isDrawerOpener(e.detail)) e.detail.timeout = DRAWER_LOAD_TIMEOUT_MS;
    });
    // On beforeSend, not beforeRequest: a request another listener cancels
    // must not leave the placeholder up.
    document.body.addEventListener("htmx:beforeSend", function (e) {
      if (!isDrawerOpener(e.detail)) return;
      drawerOpener = e.detail.elt.id || null;
      drawerLoading(e.detail.xhr);
    });
    // Only the current opener's answer, or the answer to a form still in the
    // open drawer, may fill it. A save answered after the drawer was closed
    // (or showed something else) must not reopen it or replace its content;
    // its HX-Trigger (toast, refresh) has already run by now.
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      var d = e.detail, drawer = $("#pf-drawer");
      if (!drawer || d.target !== drawer || d.xhr === drawerLoad) return;
      var elt = d.requestConfig && d.requestConfig.elt;
      if (!(drawerIsOpen() && elt && drawer.contains(elt))) d.shouldSwap = false;
    });
    document.body.addEventListener("htmx:afterSwap", function (e) { if (e.target.id === "pf-drawer" && e.target.innerHTML.trim()) drawerLoaded(); });
    // Errors from a row action (server sends HX-Trigger: {"pf-error": "…"}). A
    // toast, because the panel's own banner is replaced by the next refresh.
    document.body.addEventListener("pf-error", function (e) {
      var said = (e.detail && e.detail.value) || "";
      toast("Couldn't do that", said, "err", -1, null, said);
    });
    document.body.addEventListener("pf-notice", function (e) {
      toast(e.detail.value, "", "info");
    });
    // A bulk action done only in part (HX-Trigger: {"pf-warn": "…"}): stays
    // until dismissed, like an error, as it names what still needs a look.
    document.body.addEventListener("pf-warn", function (e) {
      var said = (e.detail && e.detail.value) || "";
      toast("Partly done", said, "caution", -1, null, said);
    });
    document.body.addEventListener("pf-saved", drawerSaved);
  }

  var pollTrigger = /(?:^|,)\s*every\s/;
  var stateTrigger = /(?:^|,)\s*pf:state(?:\s|,|$)/;
  function refreshTriggers(el) { return el.getAttribute("hx-trigger") || ""; }
  // A panel waiting on a value adds a one-shot look-again (data-pf-repoll,
  // e.g. the Overview KPIs) that loads into the panel like its own poll.
  function isRepoll(req) { return !!(req && req.elt && req.elt.hasAttribute && req.elt.hasAttribute("data-pf-repoll")); }
  function isBackgroundRefresh(req) {
    // htmx's timer (and the first load on the same element) has no DOM event.
    return req && req.verb === "get" && (isRepoll(req) || (req.triggeringEvent
      ? req.triggeringEvent.type === "pf:state"
      : pollTrigger.test(refreshTriggers(req.elt))));
  }
  document.addEventListener("htmx:beforeRequest", function (e) {
    if (document.hidden && isBackgroundRefresh(e.detail.requestConfig)) e.preventDefault();
  });
  function refreshOnReturn() {
    if (!window.htmx) return;
    htmx.trigger(document.body, "pf:state");
    // Timed panels without a state listener (e.g. Rewards) also missed ticks.
    $$("[hx-get][hx-trigger]").forEach(function (el) {
      var triggers = refreshTriggers(el);
      if (pollTrigger.test(triggers) && !stateTrigger.test(triggers)) {
        htmx.ajax("GET", el.getAttribute("hx-get"), { source: el }).catch(function () {});
      }
    });
  }

  document.addEventListener("htmx:afterSwap", function (e) {
    if (e.target.id !== "status-strip") return;
    var summary = $("#overview-summary");
    var items = summary && $("[data-overview-summary]", e.target);
    if (items) summary.textContent = items.dataset.overviewSummary;
  });

  // ── top bar items (Settings → Top bar) ──────────────────────────────────
  // "pf-strip" holds only what this browser changed from the defaults,
  // {"on":[keys],"off":[keys]}, so an item added later shows as its default
  // says. The server owns the item list and the defaults (#status-strip
  // data-strip-keys, data-strip-defaults).
  function stripChanges() {
    var saved = null;
    try { saved = JSON.parse(pref("pf-strip", "{}")); } catch (e) {}
    function keys(v) { return Array.isArray(v) ? v.filter(function (k) { return typeof k === "string"; }) : []; }
    return { on: keys(saved && saved.on), off: keys(saved && saved.off) };
  }
  // "stripKeys" (every item, in order) or "stripDefaults"; null without the strip.
  function stripList(name) {
    var strip = $("#status-strip"), keys = strip && strip.dataset[name];
    return keys == null ? null : keys.split(" ").filter(Boolean);
  }
  // The keys this browser shows, in the strip's order. Built from the known
  // keys, so whatever pf-strip holds adds no unknown or repeated key. null on
  // a page without the strip.
  function stripShown() {
    var keys = stripList("stripKeys"), defaults = stripList("stripDefaults"); if (!keys || !defaults) return null;
    var ch = stripChanges();
    return keys.filter(function (k) { return defaults.indexOf(k) >= 0 ? ch.off.indexOf(k) < 0 : ch.on.indexOf(k) >= 0; });
  }
  function refreshStrip() {
    var strip = $("#status-strip");
    if (strip && window.htmx) htmx.trigger(strip, "pf:strip");
  }
  function syncStripBoxes() {
    var shown = stripShown() || [];
    $$("[data-strip-key]").forEach(function (b) { b.checked = shown.indexOf(b.dataset.stripKey) >= 0; });
    $$("[data-strip-pending]").forEach(function (el) { el.removeAttribute("data-strip-pending"); });
  }
  function saveStrip(ch) {
    try {
      if (ch.on.length || ch.off.length) localStorage.setItem("pf-strip", JSON.stringify(ch));
      else localStorage.removeItem("pf-strip");
    } catch (e) {}
    syncStripBoxes();
    refreshStrip();
  }
  // Saves the changes from the defaults for the known keys only.
  function setStripItem(key, show) {
    var defaults = stripList("stripDefaults") || [], shown = stripShown() || [], ch = { on: [], off: [] };
    (stripList("stripKeys") || []).forEach(function (k) {
      var on = k === key ? show : shown.indexOf(k) >= 0, isDefault = defaults.indexOf(k) >= 0;
      if (on && !isDefault) ch.on.push(k);
      if (!on && isDefault) ch.off.push(k);
    });
    saveStrip(ch);
  }
  document.addEventListener("change", function (e) {
    if (e.target.matches("[data-strip-key]")) setStripItem(e.target.dataset.stripKey, e.target.checked);
  });
  // Another tab changed the choice (or cleared storage): follow it.
  window.addEventListener("storage", function (e) {
    if (e.key !== "pf-strip" && e.key !== null) return;
    syncStripBoxes();
    refreshStrip();
  });
  // Every strip request (its poll, a refresh, the quick re-look, the catch-up
  // after the tab was hidden) names the items to show. Registered before htmx
  // loads the strip, so the first request carries them too.
  document.addEventListener("htmx:configRequest", function (e) {
    if (e.detail.path.split("?")[0] !== "/status/strip") return;
    var shown = stripShown();
    if (shown) e.detail.parameters.items = shown.join(",");
  });

  // ── top bar overflow ────────────────────────────────────────────────────
  // Items that don't fit move, from the end, behind a "+N more" button before
  // the gear; it lists them in #pf-strip-more. Refitted right after every swap
  // (before the browser paints, so nothing flickers) and whenever the window
  // or the bar resizes. An open list stays open across the poll, with new values.
  var stripMoreOpen = false, stripFocus = null;
  // Whether the row's content (up to the gear) reaches past the room it has
  // on screen. The app keeps a minimum width, so on a phone the row runs past
  // the window's right edge: the room is the row's width or what of it the
  // window shows, whichever is less, measured as if unscrolled.
  function overflowing(row) {
    var box = row.getBoundingClientRect(), gear = $(".strip-gear", row);
    var room = Math.min(row.clientWidth, document.documentElement.clientWidth - (box.left + window.scrollX));
    var reach = gear ? gear.getBoundingClientRect().right - box.left : row.scrollWidth;
    return reach > room + 0.5;
  }
  // A separator shows only between shown items of different groups.
  function tidySeps(row) {
    var seen = false, sep = null;
    Array.prototype.forEach.call(row.children, function (el) {
      if (el.classList.contains("strip-sep")) { el.hidden = true; if (seen) sep = el; }
      else if (el.classList.contains("strip-item") && !el.hidden) { if (sep) { sep.hidden = false; sep = null; } seen = true; }
    });
  }
  // Under the button, kept inside the window; placed within the bar, which
  // contains it (the bar's backdrop-filter would also capture position: fixed).
  function placeStripMore(more, pop) {
    var r = more.getBoundingClientRect(), bar = (pop.offsetParent || document.body).getBoundingClientRect();
    var left = Math.max(8, Math.min(r.left, document.documentElement.clientWidth - pop.offsetWidth - 8));
    pop.style.top = Math.round(r.bottom + 6 - bar.top) + "px";
    pop.style.left = Math.round(left - bar.left) + "px";
  }
  function closeStripMore(returnFocus, how) {
    var pop = $("#pf-strip-more"), more = $("#status-strip .strip-more");
    if (stripMoreOpen) sheetGone(how);   // not on every refresh of the row
    stripMoreOpen = false;
    if (pop) pop.hidden = true;
    if (more) { more.setAttribute("aria-expanded", "false"); if (returnFocus) more.focus(); }
  }
  function openStripMore() {
    var pop = $("#pf-strip-more"), more = $("#status-strip .strip-more"); if (!pop || !more) return;
    stripMoreOpen = true;
    pop.hidden = false;
    more.setAttribute("aria-expanded", "true");
    placeStripMore(more, pop);
  }
  // The row's "+N more" button, made hidden the first time; a refit reuses it.
  function stripMoreButton(row) {
    var more = $(".strip-more", row);
    if (more) return more;
    more = document.createElement("button");
    more.type = "button";
    more.className = "strip-more";
    more.dataset.action = "strip-more";
    more.setAttribute("aria-controls", "pf-strip-more");
    more.hidden = true;
    row.insertBefore(more, $(".strip-gear", row));
    return more;
  }
  function fitStrip() {
    var row = $("#status-strip .strip-items"), pop = $("#pf-strip-more"); if (!row || !pop) return;
    var items = $$(".strip-item", row), more = stripMoreButton(row), over = [];
    // Hiding the button to measure drops its focus: given back below.
    var focused = document.activeElement === more;
    items.forEach(function (el) { el.hidden = false; });
    more.hidden = true;
    tidySeps(row);
    if (items.length && overflowing(row)) {
      more.hidden = false;
      var i = items.length;
      do {
        i--;
        items[i].hidden = true;
        over.unshift(items[i]);
        more.innerHTML = "+" + over.length + ' more<svg class="i sm" aria-hidden="true"><use href="#i-chev-down"/></svg>';
        tidySeps(row);
      } while (i > 0 && overflowing(row));
    }
    if (!over.length) {
      closeStripMore(false, "itself");
      pop.replaceChildren();
      // Nothing behind the button any more: focus goes on to the gear.
      if (focused) $(".strip-gear", row).focus();
      return;
    }
    pop.replaceChildren.apply(pop, over.map(function (el) { var c = el.cloneNode(true); c.hidden = false; return c; }));
    if (stripMoreOpen) openStripMore(); else more.setAttribute("aria-expanded", "false");
    if (focused && document.activeElement !== more) more.focus();
  }
  document.addEventListener("htmx:beforeSwap", function (e) {
    if (e.detail.target.id !== "status-strip") return;
    // An answer for another item set was asked before the choice changed: it
    // would put the old items back. The change sent its own request.
    var shown = stripShown(), url = e.detail.xhr && e.detail.xhr.responseURL;
    if (shown && url && new URL(url).searchParams.get("items") !== shown.join(",")) {
      e.detail.shouldSwap = false;
      return;
    }
    // A swap replaces the button and the gear: keep the keyboard focus on them.
    var a = document.activeElement;
    stripFocus = a && e.detail.target.contains(a) ? [".strip-more", ".strip-gear"].filter(function (s) { return a.matches(s); })[0] : null;
  });
  document.addEventListener("htmx:afterSwap", function (e) {
    if (e.target.id !== "status-strip") return;
    fitStrip();
    // The button is gone if everything fits now: the gear takes its focus.
    var f = stripFocus && ($(stripFocus + ":not([hidden])", e.target) || $(".strip-gear", e.target));
    stripFocus = null;
    if (f) f.focus();
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && stripMoreOpen) closeStripMore(true);
  });
  document.addEventListener("click", function (e) {
    if (stripMoreOpen && !e.target.closest("#pf-strip-more, .strip-more")) closeStripMore(false);
  });
  function watchStripWidth() {
    var bar = $(".strip"); if (!bar) return;
    // The window: on a phone the bar keeps the app's minimum width, so only the window changes.
    window.addEventListener("resize", fitStrip);
    // The bar's own width (sidebar fold), never the items': no refit loop.
    if (window.ResizeObserver) new ResizeObserver(function () { fitStrip(); }).observe(bar);
  }

  // ── row actions win over their panel's refresh ──────────────────────────
  // A row action (Pause, Remove…) answers with its live panel re-rendered, and
  // so does the panel's own background refresh. A refresh that started before
  // the action could land after it and show the old state (or swap away the
  // clicked button). So an action aborts its panel's refresh in flight, and
  // refreshes are refused until the panel's last action has answered, then
  // run once if any was refused. Actions never wait for or abort each other.
  var panelWork = new WeakMap();   // live panel → { actions, refresh, missed }
  function isLivePanel(el) {
    var triggers = el ? refreshTriggers(el) : "";
    return pollTrigger.test(triggers) || stateTrigger.test(triggers);
  }
  function work(panel) {
    var w = panelWork.get(panel);
    if (!w) { w = { actions: 0, refresh: null, missed: false }; panelWork.set(panel, w); }
    return w;
  }
  document.addEventListener("htmx:beforeRequest", function (e) {
    var d = e.detail, w = isLivePanel(d.target) && panelWork.get(d.target);
    if (w && w.actions > 0 && isBackgroundRefresh(d.requestConfig)) { w.missed = true; e.preventDefault(); }
  });
  // Counted once the request is really sent, and released on the XHR's own
  // loadend (after htmx has swapped the response, and also on an error, a
  // timeout or an abort): htmx:afterRequest goes to the clicked button, which
  // another action's answer may already have taken off the page.
  document.addEventListener("htmx:beforeSend", function (e) {
    var d = e.detail, panel = d.target, xhr = d.xhr;
    if (!isLivePanel(panel)) return;
    var w = work(panel);
    if (isBackgroundRefresh(d.requestConfig)) {
      w.refresh = xhr;
      xhr.addEventListener("loadend", function () { if (w.refresh === xhr) w.refresh = null; });
      return;
    }
    w.actions++;
    var released = false, limit;
    function release() {
      if (released) return;
      released = true; clearTimeout(limit);
      w.actions--;
      if (w.actions > 0 || !w.missed) return;
      w.missed = false;
      if (panel.isConnected) htmx.ajax("GET", panel.getAttribute("hx-get"), { source: panel }).catch(function () {});
    }
    xhr.addEventListener("loadend", release);
    // An answer that never comes (a hung connection) stops holding the
    // panel's refreshes back after 30s, and the panel catches up once.
    limit = setTimeout(function () { w.missed = true; release(); }, 30000);
    if (w.refresh) w.refresh.abort();
  });

  // ── refreshes keep your place ───────────────────────────────────────────
  // Live fragments (the Markets table every 5s, the Overview book every 10s)
  // are replaced wholesale, Farms only when it can't go farm by farm (below).
  // Focus survives because every control in them has a stable id (htmx
  // restores focus by id); the sideways scroll of their tables is carried
  // across the swap here.
  var keptScroll = null, lastRefreshHtml = new WeakMap();
  var duplicateOob = null;
  // The Farms table takes long to redraw whole. A refresh with the same farms
  // in the same order replaces only those that differ from the last answer;
  // any other answer is swapped in whole. The panel asks for it with hx-ext,
  // and htmx does the rest as in every swap: the focus, htmx:afterSwap on the
  // panel, the new buttons.
  var CHANGED_FARMS = "changed-farms", FARM = '<tbody class="group">', FARM_END = "</tbody>";
  // An answer as { farms, around }; null if it is not just the table, as with
  // an error over it or without farms.
  function readTable(html) {
    var parts = html.split(FARM), around = [parts.shift()], farms = [];
    var whole = parts.every(function (part) {
      var cut = part.split(FARM_END);
      farms.push(cut[0]);
      around.push(cut[1]);
      return cut.length === 2;
    });
    around = around.join(FARM);
    return whole && /^\s*<div class="tbl-wrap"/.test(around) && /<\/table>\s*<\/div>\s*$/.test(around) ? { farms: farms, around: around } : null;
  }
  // The farms to replace, each as its element on the page and the new one, or
  // null for the whole table.
  function changedFarms(panel, html) {
    var last = lastRefreshHtml.get(panel), was = last && readTable(last), now = was && readTable(html);
    var drawn = $$("tbody.group", panel);
    if (!now || now.around !== was.around || now.farms.length !== drawn.length) return null;
    function isChanged(_, i) { return now.farms[i] !== was.farms[i]; }
    function idOf(farm) { var pick = $(".bulk-pick", farm); return pick && pick.id; }
    var olds = drawn.filter(isChanged), answer = document.createElement("template");
    answer.innerHTML = now.farms.filter(isChanged).map(function (farm) { return FARM + farm + FARM_END; }).join("");
    var news = Array.from(answer.content.childNodes);
    var fits = news.length === olds.length && news.every(function (farm, i) {
      return farm.nodeName === "TBODY" && idOf(farm) && idOf(farm) === idOf(olds[i]);
    });
    return fits ? olds.map(function (old, i) { return { old: old, now: news[i] }; }) : null;
  }
  // Set in htmx:beforeSwap, where a full swap is still possible: after a swap
  // that failed, htmx fills the panel with what it was given for this one.
  var farmsToSwap = null;
  if (window.htmx) htmx.defineExtension(CHANGED_FARMS, {
    handleSwap: function (style) {
      if (style !== CHANGED_FARMS) return false;
      var farms = farmsToSwap, open = new Set();
      farmsToSwap = null;
      // Each farm goes in as the old one was drawn, hidden or with open legs:
      // htmx puts the focus back next, which lays the page out. An open leg
      // may be in another farm now.
      farms.forEach(function (f) { $$(".is-open .leg-more", f.old).forEach(function (btn) { open.add(btn.id); }); });
      return farms.map(function (f) {
        f.now.hidden = f.old.hidden;
        $$("tr .leg-more", f.now).forEach(function (btn) { if (open.has(btn.id)) showLeg(btn, true); });
        f.old.replaceWith(f.now);
        return f.now;
      });
    },
  });
  document.addEventListener("htmx:beforeSwap", function (e) {
    var d = e.detail, t = d.target; keptScroll = farmsToSwap = null;
    if (!d.shouldSwap || !t) return;
    if (isBackgroundRefresh(d.requestConfig)) {
      // The menu might have opened after the refresh request went out.
      if ($(".copy-menu:not([hidden])", t)) { d.shouldSwap = false; return; }
      // A response that asks to look again is swapped in even unchanged: the
      // swap is what re-arms its one-shot look-again.
      if (lastRefreshHtml.get(t) === d.serverResponse && d.serverResponse.indexOf("data-pf-repoll") === -1) {
        if (d.serverResponse.indexOf("hx-swap-oob") === -1) { d.shouldSwap = false; return; }
        d.swapOverride = "none";
        // The immediate "none" swap still runs OOB swaps, without passing them the XHR.
        duplicateOob = d.xhr;
        return;
      }
      if (t.getAttribute("hx-ext") === CHANGED_FARMS) farmsToSwap = changedFarms(t, d.serverResponse);
      if (farmsToSwap) {
        d.swapOverride = CHANGED_FARMS;
        d.serverResponse = "";   // read already
        return;
      }
    }
    var wraps = $$(".tbl-wrap", t);
    if (wraps.some(function (w) { return w.scrollLeft > 0; })) keptScroll = { target: t, left: wraps.map(function (w) { return w.scrollLeft; }) };
  });
  document.addEventListener("htmx:oobBeforeSwap", function (e) {
    if (!duplicateOob) return;
    var d = e.detail, replacement = d.fragment.firstChild;
    if (replacement && !replacement.nextSibling && d.target.isEqualNode(replacement)) d.shouldSwap = false;
  });
  document.addEventListener("htmx:afterRequest", function (e) {
    if (e.detail.xhr === duplicateOob) duplicateOob = null;
  });
  document.addEventListener("htmx:afterSwap", function (e) {
    var d = e.detail, triggers = refreshTriggers(d.target);
    if (d.xhr && (pollTrigger.test(triggers) || stateTrigger.test(triggers))) {
      lastRefreshHtml.set(d.target, d.xhr.responseText);
    }
    if (!keptScroll || keptScroll.target !== e.detail.target) return;
    var left = keptScroll.left; keptScroll = null;
    $$(".tbl-wrap", e.detail.target).forEach(function (w, i) { if (left[i]) w.scrollLeft = left[i]; });
  });

  // ── Bulk selection (Farms, Positions) ───────────────────────────────────
  // Row selection with a bulk bar. Returns null when the bar isn't on the page.
  // cfg = {
  //   bar, panel, clear,   // elements: the <form> bar, the panel htmx re-renders, the Clear button
  //   keysOf(pick),        // -> selection keys this .bulk-pick stands for (one, or several for a group line)
  //   countText(keys),     // -> text for .bulk-count from the selected keys
  //   param,               // request parameter that carries the keys
  //   question(e, keys),   // optional: rewrites e.detail.question on htmx:confirm
  //   isBusy(),            // optional: true while the caller owns the bar (e.g. a run in progress);
  //                        // sync then leaves the bar's visibility and count text alone
  //   beforeRead(),        // optional: runs before the picks are read (the page's filter hides rows in it)
  //   offered(pick),       // optional: false for a pick that can't be selected now (its row is hidden)
  // }
  // -> { keys(), selectAll(), clear(), sync(), readRows() }
  // A disabled pick is never selectable, doesn't count towards .bulk-all, and keeps the
  // checked state the server rendered.
  // Selected keys survive a re-render of the panel while an enabled pick still stands for them.
  function initBulk(cfg) {
    var bar = cfg.bar, panel = cfg.panel;
    if (!bar) return null;
    var count = $(".bulk-count", bar), all = null, picks = [];
    var selected = new Set(), selectable = new Set();
    function keys() { return Array.from(selected); }
    function sync() {
      picks.forEach(function (pick) {
        if (pick.disabled) return;
        var own = cfg.keysOf(pick), n = own.filter(function (k) { return selected.has(k); }).length;
        pick.checked = n > 0 && n === own.length;
        pick.indeterminate = n > 0 && n < own.length;
      });
      if (all) {
        all.checked = selected.size > 0 && selected.size === selectable.size;
        all.indeterminate = selected.size > 0 && selected.size < selectable.size;
      }
      if (cfg.isBusy && cfg.isBusy()) return;
      bar.hidden = selected.size === 0;
      count.textContent = cfg.countText(keys());
    }
    function readRows() {
      if (cfg.beforeRead) cfg.beforeRead();
      all = $(".bulk-all", panel);
      picks = $$(".bulk-pick", panel);
      selectable.clear();
      picks.forEach(function (pick) {
        if (!pick.disabled && (!cfg.offered || cfg.offered(pick))) cfg.keysOf(pick).forEach(function (k) { selectable.add(k); });
      });
      selected.forEach(function (k) { if (!selectable.has(k)) selected.delete(k); });
      sync();
    }
    // Table order, not tick order: the confirm names and the posted keys follow it.
    function selectAll() {
      selected.clear();
      selectable.forEach(function (k) { selected.add(k); });
      sync();
    }
    function clear() {
      selected.clear();
      sync();
    }
    panel.addEventListener("change", function (e) {
      var pick = e.target;
      if (pick === all) {
        if (pick.checked) selectAll(); else clear();
      } else if (pick.matches(".bulk-pick") && !pick.disabled) {
        var on = pick.checked;
        cfg.keysOf(pick).forEach(function (k) { if (on) selected.add(k); else selected.delete(k); });
        sync();
      }
    });
    panel.addEventListener("htmx:afterSwap", function (e) { if (e.target === panel) readRows(); });
    cfg.clear.addEventListener("click", function (e) {
      clear();
      // On a phone the bar is always on screen, the select-all box is not: a
      // tap leaves the page where it is, a key press shows where the focus went.
      if (all) all.focus({ preventScroll: PHONE.matches && e.detail > 0 });
    });
    if (cfg.question) {
      bar.addEventListener("htmx:confirm", function (e) {
        if (e.detail.question) cfg.question(e, keys());
      });
    }
    bar.addEventListener("htmx:configRequest", function (e) {
      if (!selected.size) { e.preventDefault(); return; }
      e.detail.parameters[cfg.param] = keys();
    });
    readRows();
    return { keys: keys, selectAll: selectAll, clear: clear, sync: sync, readRows: readRows };
  }

  // ── Farms: search and filters ───────────────────────────────────────────
  // The row over the table (templates/markets.html). The server marks each leg
  // by its own clock (data-marks); a chip asks for one mark (data-only), and a
  // farm fits when one of its legs has every mark asked for. A second filter
  // is a second mark and a second chip: nothing here names one. A mark the
  // server doesn't know yet is in data-unsure, and never counts as a no.
  // While anything filters, the farms shown are a fixed set, so a refresh or
  // an action's answer never moves another farm under the pointer. The set is
  // worked out again only when the user types, presses a chip or Show all, or
  // comes back to the tab, and while no farm is shown: nothing can move then.
  // The numbers are always the table's own.
  // reread: has the bulk selection read the table again. It calls hide first,
  // so a farm is hidden and its tick gone in the same task.
  var FARMS_TYPING_MS = 1000;
  var FARMS_CATCH_UP_MS = 30000;
  function farmCid(pick) { return pick.dataset.cid.toLowerCase(); }
  function initFarmsFilter(panel, reread) {
    var tools = $("#farms-tools"), box = $("#farms-q"), count = $("#farms-count"), none = $("#farms-none");
    var chips = $$("[data-only]", tools);
    var shown = null;        // cids of the farms shown; null: every farm, also one still to come
    var returning = false;   // back on the tab, and no answer since is in the table yet
    var catchUpUntil = 0;    // and until then the later ones count too, while they leave a mark open
    var changedAt = -SETTLE_MS;   // when an answer or the return last changed the farms shown
    var click = null;        // the last one on a chip or Show all: { at, x, y }
    var typing = 0;          // the timer of the last key press, while it runs
    var missed = false;      // a refresh was refused meanwhile
    function farms() { return $$("tbody.group", panel); }
    function pickOf(farm) { return $(".bulk-pick", farm); }
    function isOn(chip) { return chip.getAttribute("aria-pressed") === "true"; }
    function press(chip, on) { chip.setAttribute("aria-pressed", String(on)); chip.classList.toggle("selected", on); }
    // One leg that has the mark of every one of these chips.
    function legOf(asked) { return asked.map(function (c) { return '[data-marks~="' + c.dataset.only + '"]'; }).join(""); }
    function unsureOf(c) { return '[data-unsure~="' + c.dataset.only + '"]'; }
    // One leg that has, or may still turn out to have, every one of these marks.
    function maybeOf(asked) { return asked.map(function (c) { return ":is(" + legOf([c]) + "," + unsureOf(c) + ")"; }).join(""); }
    function say(el, text) { if (el.textContent !== text) el.textContent = text; }
    function fold(s) { return s.toLowerCase().normalize("NFD").replace(/\p{M}/gu, ""); }
    function partsOf(link) { return link.pathname.split("/").filter(Boolean); }
    // A pasted link, read as parse_link in src/rewards/gamma_resolve.rs does:
    // one to an event or a game asks for every farm with its last part in
    // their own link, one to a market for the farms whose link ends in it. An
    // event and one of its markets can share a name. Any other text asks for
    // the farms with its words in their name.
    function textFits(text) {
      var url = webUrl(text), link = url && readBox(text), slug = link && link.slug;
      if (slug) {
        var path = partsOf(url);
        if (path.length > 1 && /^[a-z]{2}(-[a-z]{2})?$/i.test(path[0])) path.shift();   // a language
        var whole = path[0] === "event" ? path.length === 2 : /^e?sports$/.test(path[0]) && path.length > 2;
        return function (farm) {
          var own = partsOf($("a.ext", farm)).slice(1);   // the first is the route, not a name
          return whole ? own.indexOf(slug) >= 0 : own[own.length - 1] === slug;
        };
      }
      var words = fold(text).split(/\s+/);
      return function (farm) {
        var name = fold(pickOf(farm).dataset.label);
        return words.every(function (w) { return name.indexOf(w) >= 0; });
      };
    }
    // keep: a farm shown now stays while it isn't known whether it still fits.
    function choose(keep) {
      var text = box.value.trim(), asked = chips.filter(isOn), was = keep && shown;
      if (!text && !asked.length) { shown = null; return; }
      var fits = text ? textFits(text) : function () { return true; }, leg = legOf(asked), maybe = maybeOf(asked);
      var rows = farms().filter(fits);
      shown = new Set(rows.filter(function (f) {
        return !leg || $(leg, f) || (was && was.has(farmCid(pickOf(f))) && $(maybe, f));
      }).map(function (f) { return farmCid(pickOf(f)); }));
      var open = !shown.size && maybe && rows.some(function (f) { return $(maybe, f); });
      say($("#farms-none-text"), open ? "Not every farm is checked yet."
        : asked.length + (text ? 1 : 0) > 1 ? "No farm fits all of this."
        : text ? "No farm matches “" + text + "”." : asked[0].dataset.none);
    }
    // Not asked for by the user, who may be about to click on what was there.
    function chooseUnasked() {
      var was = shown;
      choose(true);
      if (was && shown && (was.size !== shown.size || Array.from(was).some(function (cid) { return !shown.has(cid); }))) changedAt = performance.now();
    }
    function hide() {
      var all = farms(), left = 0;
      if (shown) {
        // A farm that was removed leaves the set: added again, it is a new one.
        var here = new Set(all.map(function (f) { return farmCid(pickOf(f)); }));
        shown.forEach(function (cid) { if (!here.has(cid)) shown.delete(cid); });
        // Here, as every swap gets here: htmx:afterRequest of an action whose
        // button another answer took off the page doesn't reach the document.
        if (!shown.size) chooseUnasked();
      }
      var focused = document.activeElement;
      all.forEach(function (f) {
        f.hidden = !!shown && !shown.has(farmCid(pickOf(f)));
        if (!f.hidden) left++;
      });
      tools.hidden = !all.length;
      say(count, shown && all.length ? left + " of " + all.length : String(all.length));
      chips.forEach(function (c) {
        var leg = legOf([c]), n = all.filter(function (f) { return $(leg, f); }).length;
        say($(".num", c), n || !$(unsureOf(c), panel) ? String(n) : "–");
      });
      none.hidden = left > 0 || !all.length;
      if (none.hidden && none.contains(focused)) panel.focus({ preventScroll: true });
      var table = $(".tbl-wrap", panel);
      if (table) table.hidden = !left;
      say($("#farms-note"), table && table.dataset.note || "");
    }
    function refilter(unasked) {
      var focused = document.activeElement, farm = focused && focused.closest("#markets-panel tbody.group");
      if (unasked) chooseUnasked(); else choose();
      reread();
      if (farm && farm.hidden) panel.focus({ preventScroll: true });
    }
    // Back and Reload keep the search and the filters, as on Find markets.
    function toAddress() {
      var url = new URL(location.href), text = box.value.trim();
      url.searchParams.delete("q");
      url.searchParams.delete("only");
      if (text) url.searchParams.set("q", text);
      chips.filter(isOn).forEach(function (c) { url.searchParams.append("only", c.dataset.only); });
      // A browser lets a page do this only so often, and some then throw. The
      // list matters more, and the next change writes the whole address again.
      try { browseSetUrl(url.pathname + url.search + url.hash); } catch (_) {}
    }
    // A key is never filtered by, shown or put in the address, nor is part of
    // one: no farm's name or link has this many hex digits in a row.
    function hasKey(text) { return looksSecret(text) || /[0-9a-f]{32}/i.test(text); }
    function refuse() { box.value = ""; toast(SECRET_NOTE, "", "caution", 6000); }
    function dropSecret() { if (hasKey(box.value)) refuse(); }
    function fromAddress() {
      var asked = new URLSearchParams(location.search), only = asked.getAll("only");
      // Text typed before this script was there counts for more.
      if (!box.value) box.value = asked.get("q") || "";
      dropSecret();
      chips.forEach(function (c) { press(c, only.indexOf(c.dataset.only) >= 0); });
      toAddress();   // without what it can't use
      choose();
    }
    function changed() { toAddress(); refilter(); }
    // No refresh starts while somebody types: it would redraw the whole table
    // between two keys. The one held back runs right after.
    function typed() {
      clearTimeout(typing);
      typing = setTimeout(function () {
        typing = 0;
        if (!missed) return;
        missed = false;
        htmx.ajax("GET", panel.getAttribute("hx-get"), { source: panel }).catch(function () {});
      }, FARMS_TYPING_MS);
    }
    document.addEventListener("htmx:beforeRequest", function (e) {
      if (!typing || e.detail.target !== panel || !isBackgroundRefresh(e.detail.requestConfig)) return;
      missed = true;
      e.preventDefault();
    });
    // Pasted or dropped in: looked at whole, before maxlength cuts a key short.
    box.addEventListener("beforeinput", function (e) {
      if (!e.data || !hasKey(e.data)) return;
      e.preventDefault();
      refuse();
      changed();
    });
    box.addEventListener("input", function () { typed(); dropSecret(); changed(); });
    box.addEventListener("keydown", function (e) {
      typed();
      if (e.key !== "Escape" || e.isComposing) return;
      e.preventDefault();   // some browsers empty a search box on Esc themselves
      if (!box.value) { box.blur(); return; }
      box.value = "";
      changed();
    });
    // A click right after the list changed by itself may be meant for the farm
    // that was there. It counts as touching the list, which then stands still.
    document.addEventListener("click", function (e) {
      if (!panel.contains(e.target) || !clickTooSoon(e, changedAt)) return;
      dropTap(e);
      touched();
    }, true);
    // Such a click changes what is under the pointer, at any width: the bulk
    // bar goes or the page gets short and it moves up, or the farms come back.
    // One on the same spot is then the rest of a double click, unless it is in
    // the row of the chips and the box.
    document.addEventListener("click", function (e) {
      if (click && clickTooSoon(e, click.at) && !tools.contains(e.target) && sameSpot(e, click)) dropTap(e);
    }, true);
    function clicked(e) { click = e.detail > 0 ? { at: performance.now(), x: e.clientX, y: e.clientY } : null; }
    chips.forEach(function (c) { c.addEventListener("click", function (e) { clicked(e); press(c, !isOn(c)); changed(); }); });
    $("#farms-all").addEventListener("click", function (e) {
      clicked(e);
      box.value = "";
      chips.forEach(function (c) { press(c, false); });
      changed();
      panel.focus({ preventScroll: true });   // the button is gone
    });
    // Back on the tab: from the table as it was left, then once more from the
    // first answer that gets into the table, unless the user acts on a farm
    // before that. Not under an open confirm, which names the farms its action
    // is about: then from the first one after it. After a long time away that
    // answer may know no holders yet: then from the next ones too, up to the
    // first that knows them, unless the user touches the list or the search.
    function asking() { return !$("#pf-modal").hidden; }
    function returned() {
      if (document.hidden || !shown) return;
      returning = true;
      catchUpUntil = performance.now() + FARMS_CATCH_UP_MS;
      if (!asking()) refilter(true);
    }
    document.addEventListener("visibilitychange", returned);
    window.addEventListener("pageshow", function (e) { if (e.persisted) returned(); });   // from the back/forward cache
    // The answer said why a mark asked for is open, so it may still come: a
    // farm that can't be checked at all has no such line.
    function isMarkToCome() {
      var table = $(".tbl-wrap", panel);
      return !!(table && table.dataset.note) && chips.some(function (c) { return isOn(c) && $(unsureOf(c), panel); });
    }
    function touched() { catchUpUntil = 0; }
    ["click", "keydown", "input"].forEach(function (type) {
      panel.addEventListener(type, touched, true);
      tools.addEventListener(type, touched, true);
    });
    document.addEventListener("htmx:beforeSend", function (e) {
      if (e.detail.target !== panel || isBackgroundRefresh(e.detail.requestConfig)) return;
      returning = false;
      touched();
    });
    // After the swap, in its task. One that failed, or that an open menu, sheet
    // or question kept out, is not what the table shows; one that changes
    // nothing isn't swapped in, but is.
    document.addEventListener("htmx:afterRequest", function (e) {
      if (!(returning || performance.now() < catchUpUntil) || e.detail.target !== panel || asking() || e.detail.xhr.responseText !== lastRefreshHtml.get(panel)) return;
      returning = false;
      if (!isMarkToCome()) catchUpUntil = 0;
      refilter(true);
    });
    fromAddress();
    return { hide: hide };
  }

  // ── Farms bulk actions ──────────────────────────────────────────────────
  function initMarketsBulk() {
    var panel = $("#markets-panel"); if (!panel) return;
    panel.setAttribute("hx-ext", CHANGED_FARMS);
    var bulk = null, filter = initFarmsFilter(panel, function () { bulk.readRows(); });
    function picksByCid() {
      var byCid = new Map();
      $$(".bulk-pick", panel).forEach(function (pick) { byCid.set(farmCid(pick), pick); });
      return byCid;
    }
    bulk = initBulk({
      bar: $("#markets-bulk"),
      panel: panel,
      clear: $("#markets-bulk-clear"),
      keysOf: function (pick) { return [farmCid(pick)]; },
      beforeRead: filter.hide,
      offered: function (pick) { return !pick.closest("tbody").hidden; },
      countText: function (cids) {
        var byCid = picksByCid(), markets = cids.length, legs = 0;
        cids.forEach(function (cid) { legs += Number(byCid.get(cid).dataset.legs); });
        return markets + (markets === 1 ? " market (" : " markets (") +
          legs + (legs === 1 ? " leg) selected" : " legs) selected");
      },
      param: "cid",
      question: function (e, cids) {
        var byCid = picksByCid();
        var names = cids.slice(0, 8).map(function (cid) { return "“" + byCid.get(cid).dataset.label + "”"; });
        var more = cids.length - names.length;
        e.detail.question = e.detail.elt.dataset.confirmLabel + " " + cids.length +
          (cids.length === 1 ? " market? " : " markets? ") + names.join("; ") +
          (more ? "; +" + more + " more" : "");
      },
    });
  }

  // ── Farms on a phone (below 1024 px) ────────────────────────────────────
  // There (phone.css) a leg is a two-line row whose chevron opens its
  // actions and the rest of its figures, and a market's "…" button opens the
  // market's own controls as a sheet. The table is re-rendered every few
  // seconds: open legs are kept here by their chevron's id and opened again in
  // the new rows, with the focus put back on the action that had it. While a
  // sheet is open the table's refresh waits (as it does for the copy menu), so
  // no row of the sheet is swapped away under a finger; closing it lets the
  // table catch up at once. The sheet closes on Esc, on any tap (one on a row
  // does that row's own work first), when focus leaves its rows, when the tab
  // is hidden or the page left, and when the window grows to desktop width,
  // where nothing draws it. Listeners live as long as the page.
  function initFarmsPhone() {
    var panel = $("#markets-panel"), bar = $("#markets-bulk"); if (!panel || !bar) return;
    var openLegs = new Set();           // chevron ids
    var menu = null, menuName = "";     // the open sheet's "…" button, and its name while closed
    var missed = false;                 // a refresh was refused while the sheet was open
    var focused = null;                 // id of the control in the table that had focus before a swap
    // The tap that brings up the bulk bar or a sheet, or closes one, may be the
    // first of two, and the second would land on what is now under the finger:
    // Pause, Renew, Pause both, none of which asks first.
    var menuAt = 0;
    guardBulkBar(bar, panel);
    // leaving: the page is going away. No catch-up then (a request in flight
    // can keep a page out of the back/forward cache); the next poll does it.
    function closeMenu(returnFocus, leaving) {
      var btn = menu; if (!btn) return;
      menu = null;
      // The table was replaced under it: focus going to the new button ends up here.
      if (btn.isConnected) sheetGone(); else sheetGone("itself");
      btn.setAttribute("aria-expanded", "false");
      btn.setAttribute("aria-label", menuName);
      btn.closest("td").classList.remove("menu-open");
      if (returnFocus) btn.focus();
      var catchUp = missed && !leaving;
      missed = false;
      if (catchUp) htmx.ajax("GET", panel.getAttribute("hx-get"), { source: panel }).catch(function () {});
    }
    function inMenu(el) {
      return el.closest("td") === menu.closest("td") &&
        !!el.closest(".mkt-more, .ext, [data-copy-as], .market-alerts, [id$='-group']");
    }
    // A toast is drawn over the page, not part of it: using one leaves the sheet as it is.
    function outsideMenu(el) { return !!el.closest && !el.closest(".toasts") && !inMenu(el); }
    function waits(d) {
      if (!menu || d.target !== panel || !isBackgroundRefresh(d.requestConfig)) return false;
      missed = true;
      return true;
    }
    document.addEventListener("click", function (e) { if (menu && tapTooSoon(e, menuAt)) dropTap(e); }, true);
    document.addEventListener("click", function (e) {
      if (!e.target.closest || e.target.closest(".toasts")) return;
      var was = menu;
      closeMenu(false);
      var btn = PHONE.matches && e.target.closest(".leg-more, .mkt-more");
      if (!btn || !panel.contains(btn)) return;
      if (btn.matches(".leg-more")) {
        var open = !openLegs.has(btn.id);
        if (open) openLegs.add(btn.id); else openLegs.delete(btn.id);
        showLeg(btn, open);
      } else if (btn !== was) {
        menu = btn; menuAt = performance.now();
        menuName = btn.getAttribute("aria-label");
        btn.setAttribute("aria-expanded", "true");
        btn.setAttribute("aria-label", "Close");
        btn.closest("td").classList.add("menu-open");
      }
    });
    document.addEventListener("keydown", function (e) { if (e.key === "Escape") closeMenu(true); });
    document.addEventListener("focusin", function (e) { if (menu && outsideMenu(e.target)) closeMenu(false); });
    document.addEventListener("visibilitychange", function () { if (document.hidden) closeMenu(false); });
    window.addEventListener("pagehide", function () { closeMenu(false, true); });
    PHONE.addEventListener("change", function () { if (!PHONE.matches) closeMenu(false); });
    document.addEventListener("htmx:beforeRequest", function (e) { if (waits(e.detail)) e.preventDefault(); });
    document.addEventListener("htmx:beforeSwap", function (e) { if (waits(e.detail)) e.detail.shouldSwap = false; });
    // The new rows come in closed and are opened again just below, in the
    // same task. In between htmx puts the focus back, which lays the page out
    // with the shorter table (a page scrolled to its end would be pulled up,
    // so the panel keeps its height until that task is over) and finds an
    // action of a closed leg not drawn, so it can't take the focus yet.
    // Changed farms alone go in with their legs open and need none of this. On
    // document, which hears of it once "refreshes keep your place" has decided.
    document.addEventListener("htmx:beforeSwap", function (e) {
      var d = e.detail;
      if (d.target !== panel || !d.shouldSwap || d.swapOverride === CHANGED_FARMS || !PHONE.matches) return;
      var active = document.activeElement;
      focused = active && active.id && panel.contains(active) ? active.id : null;
      if (!openLegs.size) return;
      panel.style.minHeight = panel.offsetHeight + "px";
      setTimeout(function () { panel.style.minHeight = ""; }, 0);
    });
    panel.addEventListener("htmx:afterSwap", function (e) {
      if (e.target !== panel) return;
      if (menu && !menu.isConnected) { menu = null; missed = false; sheetGone("itself"); }
      openLegs.forEach(function (id) {
        var btn = document.getElementById(id);
        if (btn) showLeg(btn, true); else openLegs.delete(id);
      });
      var again = focused && document.getElementById(focused);
      focused = null;
      if (again && document.activeElement !== again) again.focus({ preventScroll: true });
    });
  }

  function showLeg(btn, open) {
    btn.setAttribute("aria-expanded", String(open));
    btn.closest("tr").classList.toggle("is-open", open);
  }

  // ── Positions: close out resolved positions ───────────────────────────
  // The page decides once whether it offers close-out (the bar, or the note
  // in its place); the table decides again on every refresh (its picks), as
  // the engine signs in or the wallet changes. When the table's answer
  // (data-closeout) differs from the page's, reload the page, once for each
  // answer, so a page that keeps disagreeing can't reload in a loop.
  function initCloseoutSync() {
    var panel = $("#positions-panel"), body = $("#pos-body"); if (!panel || !body) return;
    var KEY = "pf-closeout-reloaded";
    body.addEventListener("htmx:afterSwap", function () {
      var marker = $("[data-closeout]", body); if (!marker) return;
      var answer = marker.dataset.closeout;
      try {
        if (answer === panel.dataset.closeout) { sessionStorage.removeItem(KEY); return; }
        if (sessionStorage.getItem(KEY) === answer) return;
        sessionStorage.setItem(KEY, answer);
      } catch (_) { return; }   // no guard without storage: no reload
      location.reload();
    });
  }

  // The bar posts the picked ids to the dry run, whose answer fills the dialog
  // (#pf-closeout-body). The dialog's own form, not the live selection, starts
  // the run; its answer is the poller, put into #closeout-status. While the
  // run starts, and while the poller says a job runs (data-running), the bar
  // is disabled ("Starting…", then "Closing N…"). The poller that sees the
  // job finish sends pf-result (the toast).
  function initPositionsCloseout() {
    var bar = $("#positions-bulk"); if (!bar) return;
    var panel = $("#positions-panel"), status = $("#closeout-status");
    var dlg = $("#pf-closeout"), body = $("#pf-closeout-body");
    var controls = $(".bulk-controls", bar), count = $(".bulk-count", bar), go = $("#positions-closeout");
    // The run's request while it is on its way. Until it answers, the dialog
    // stays open and the bar can't open another: only that answer can start
    // the poller, and it needs the dialog's button still on the page.
    var starting = null;
    // Each opening of the dialog is a generation; an answer to a request of an
    // older one is dropped. Dry runs still on their way are aborted on close.
    var gen = 0, genOf = new WeakMap(), dryRuns = new Set(), openedAt = 0;
    var filledAt = 0;   // when the dialog last got an answer
    guardBulkBar(bar, $("#pos-body"));
    // Requests whose answer was swapped in.
    var answered = new WeakSet();
    // Time limits (ms). The run re-plans (up to 45 s) and may create the
    // builder key (two calls of up to 20 s each) before it answers.
    var RUN_TIMEOUT_MS = 120000, DRY_RUN_TIMEOUT_MS = 60000, STATUS_TIMEOUT_MS = 20000;
    // Windows' default double-click time; the drawer's 400 ms is too short here.
    var DOUBLE_CLICK_MS = 500;
    var NO_ANSWER = "No answer from the bot. The close-out may have started; the status below updates " +
      "within 15 s. Close this and check before trying again.";
    function running() { return $("#closeout-poll[data-running]", status); }
    var bulk = initBulk({
      bar: bar,
      panel: $("#pos-body"),
      clear: $("#positions-bulk-clear"),
      keysOf: function (pick) { return pick.dataset.pos.split(" "); },
      countText: function (ids) { return ids.length + " selected"; },
      param: "pos",
      isBusy: function () { return !!running() || !!starting; },
    });

    function syncBusy() {
      var poll = running(), all = $("#positions-select-resolved");
      if (all) all.hidden = !!(poll || starting);
      if (poll || starting) {
        bar.hidden = false;
        controls.disabled = true;
        count.textContent = poll ? "Closing " + poll.dataset.count + "…" : "Starting…";
      } else if (controls.disabled) {
        controls.disabled = false;
        bulk.sync();
      }
    }
    // The poller replaces itself every 2 s, and a run or a page load fills it.
    new MutationObserver(syncBusy).observe(status, { childList: true, subtree: true });
    // #closeout-status looks again every 15 s, so a job begun elsewhere (or
    // during a reload) shows up; not while a poller runs or a run starts.
    status.addEventListener("htmx:beforeRequest", function (e) {
      if (e.detail.elt === status && (running() || starting)) e.preventDefault();
    });
    function lookAtStatus() {
      htmx.ajax("GET", status.getAttribute("hx-get"), { source: status, target: status, swap: "innerHTML" }).catch(function () {});
    }
    // A timed-out look or poll swaps nothing; the next tick asks again.
    document.body.addEventListener("htmx:configRequest", function (e) {
      var elt = e.detail.elt;
      if (elt === go || elt.id === "pf-closeout-recheck") e.detail.timeout = DRY_RUN_TIMEOUT_MS;
      else if (elt.id === "pf-closeout-ok") e.detail.timeout = RUN_TIMEOUT_MS;
      else if (elt === status || status.contains(elt)) e.detail.timeout = STATUS_TIMEOUT_MS;
    });
    $("#pos-body").addEventListener("click", function (e) {
      if (e.target.closest("#positions-select-resolved")) bulk.selectAll();
    });
    // A re-rendered table brings "Select all resolved" back; hide it again while a job runs.
    $("#pos-body").addEventListener("htmx:afterSwap", syncBusy);
    document.body.addEventListener("pf-result", function (e) {
      var d = e.detail;
      toast(d.title, d.body, d.tone, d.tone === "caution" ? -1 : undefined);
      bulk.clear();
    });

    function isOpen() { return !dlg.hidden; }
    function focusCancel() { var c = $("#pf-closeout-cancel", body); if (c) c.focus(); }
    function abortDryRuns() { dryRuns.forEach(function (xhr) { xhr.abort(); }); dryRuns.clear(); }
    function open(n) {
      closeBell(false);   // one Esc must not close both
      gen++; abortDryRuns();
      openedAt = performance.now();
      body.replaceChildren($("#pf-closeout-loading").content.cloneNode(true));
      $("#pf-closeout-title", body).textContent = "Checking " + n + (n === 1 ? " position…" : " positions…");
      dlg.hidden = false;
      focusCancel();
    }
    // The run ended without an answer the dialog could show (a failed
    // connection, a time-out, a server error): the job may have started. Its
    // confirm is never offered again; the status shows what happened.
    function noAnswer() {
      var ok = $("#pf-closeout-ok", body); if (ok) ok.remove();
      var cancel = $("#pf-closeout-cancel", body); if (cancel) cancel.disabled = false;
      var note = document.createElement("div");
      note.className = "alert warn"; note.setAttribute("role", "alert");
      note.innerHTML = '<svg class="i"><use href="#i-warn"/></svg><span></span>';
      $("span", note).textContent = NO_ANSWER;
      var form = $("#pf-closeout-form", body);
      if (form) form.before(note); else body.append(note);
      focusCancel();
      lookAtStatus();
    }
    function close() {
      if (!isOpen() || starting) return;
      gen++; abortDryRuns();
      dlg.hidden = true; sheetGone();
      syncBusy();
      if (!bar.hidden && !controls.disabled) go.focus();
      else panel.focus({ preventScroll: true });
    }
    // On beforeSend, not beforeRequest: a request another listener cancels
    // (nothing picked) must not open the dialog.
    document.body.addEventListener("htmx:beforeSend", function (e) {
      var elt = e.detail.elt, xhr = e.detail.xhr;
      if (elt === go) open(bulk.keys().length);
      else if (!body.contains(elt)) return;
      genOf.set(xhr, gen);
      if (elt === go || elt.id === "pf-closeout-recheck") dryRuns.add(xhr);
      // The run re-plans first, and "Check again" is a new dry run: both can take a while.
      if (elt.id === "pf-closeout-ok" || elt.id === "pf-closeout-recheck") {
        elt.dataset.label = elt.textContent;
        elt.textContent = "Checking…"; elt.disabled = true;
      }
      if (elt.id === "pf-closeout-ok") {
        starting = xhr;
        var cancel = $("#pf-closeout-cancel", body); if (cancel) cancel.disabled = true;
        syncBusy();
      }
      // After htmx's own load handler, so after the answer is swapped in.
      xhr.addEventListener("loadend", function () {
        dryRuns.delete(xhr);
        // "Check again" with no answer (a failed connection, a time-out): it can be pressed again.
        if (elt.id === "pf-closeout-recheck" && !answered.has(xhr) && elt.isConnected) {
          elt.textContent = elt.dataset.label; elt.disabled = false;
        }
        if (starting !== xhr) return;
        starting = null;
        if (answered.has(xhr)) {
          var c = $("#pf-closeout-cancel", body); if (c) c.disabled = false;
        } else noAnswer();
        syncBusy();
      });
    });
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      var d = e.detail;
      // A status look that went out before a run started must not replace its poller.
      if (d.target === status && d.requestConfig && d.requestConfig.elt === status && (running() || starting)) { d.shouldSwap = false; return; }
      if (d.target !== body) return;
      // An answer for a dialog that was closed (or closed and opened again) has nowhere to go.
      if (!isOpen() || genOf.get(d.xhr) !== gen) { d.shouldSwap = false; return; }
      // A refused request (an expired session, too many ids) says why in the dialog.
      if (d.xhr.status === 400 || d.xhr.status === 403) { d.shouldSwap = true; d.isError = false; }
    });
    document.body.addEventListener("htmx:afterSwap", function (e) {
      var d = e.detail;
      if (d.xhr) answered.add(d.xhr);
      if (d.target === body) { filledAt = performance.now(); focusCancel(); }
      // The run started: its poller went into #closeout-status.
      else if (d.target === status && d.xhr && d.xhr === starting) { starting = null; close(); }
    });
    // The second click of a double-click on "Close out" lands in the dialog
    // its first click opened: it must not close it or press a button there.
    // On a phone the dialog is a sheet: it takes no tap at all that soon, and
    // its confirm none right after the answer that brought it, which can put it
    // under a finger tapping the greyed button (or "Check again") in its place.
    function doubleClickRest(e) {
      return (e.detail > 1 && performance.now() - openedAt < DOUBLE_CLICK_MS) || tapTooSoon(e, openedAt) ||
        (!!e.target.closest("#pf-closeout-ok") && tapTooSoon(e, filledAt));
    }
    function dropDoubleClickRest(e) { if (doubleClickRest(e)) dropTap(e); }
    dlg.addEventListener("mousedown", dropDoubleClickRest, true);
    dlg.addEventListener("click", dropDoubleClickRest, true);
    dlg.addEventListener("click", function (e) {
      if (doubleClickRest(e)) return;
      if (e.target === dlg || e.target.closest("#pf-closeout-cancel")) close();
    });
    document.addEventListener("keydown", function (e) {
      if (!isOpen()) return;
      if (e.key === "Escape") close();
      else if (e.key === "Tab") trapTab(e, dlg);
    });
    syncBusy();
  }

  // ── "Added to your farms" after Start farming ─────────────────────────
  // The start request answers with a redirect to Markets; note the market in
  // sessionStorage and say so on the next page.
  document.addEventListener("htmx:afterRequest", function (e) {
    var d = e.detail;
    // (htmx follows HX-Redirect before it sets d.successful, so check the status.)
    // Only the start's own target counts: a refused request (session ended) also
    // carries HX-Redirect, to /login or /welcome, and added nothing.
    if (!d || !d.elt || d.elt.id !== "order-form" || !d.xhr || d.xhr.status < 200 || d.xhr.status >= 300 || d.xhr.getResponseHeader("HX-Redirect") !== "/markets") return;
    var h = $(".mv-head h1");
    try { sessionStorage.setItem("pf-started", ((h && h.textContent) || "").trim().slice(0, 200)); } catch (_) {}
  });
  function startedToast() {
    var q = null;
    try { q = sessionStorage.getItem("pf-started"); sessionStorage.removeItem("pf-started"); } catch (_) {}
    if (q !== null) toast("Added to your farms", q, "info", 8000);
  }

  // ── picker: markets without rewards are tucked away ────────────────────
  function setPickerDim(hide) {
    var b = $('[data-action="picker-toggle"]'); if (!b) return;
    $$("#picker-table tr.dim").forEach(function (r) { r.hidden = hide; });
    b.dataset.shown = hide ? "" : "1";
    b.textContent = (hide ? "Show " : "Hide ") + b.dataset.n + " markets without rewards";
  }
  function initPicker() { var more = $(".picker-more"); if (!more) return; more.hidden = false; setPickerDim(true); }

  // ── activity: load older ────────────────────────────────────────────────
  // Load older (templates/_activity_more.html) swaps its line for the next
  // 300 older rows and a new line. They get the viewer's days and times, and
  // fold, a run carrying on across the seam. Focus goes to the new line's
  // button, or to its note when there is nothing older. htmx sends
  // afterSwap once per swapped element (hundreds here): true for each of
  // those, and the whole feed is done once, after the last.
  var olderQueued = false;
  function loadedOlder(e) {
    if (!e.detail || !e.detail.target || e.detail.target.id !== "activity-more") return false;
    if (olderQueued) return true;
    olderQueued = true;
    var lost = !document.activeElement || document.activeElement === document.body;
    queueMicrotask(function () {
      olderQueued = false;
      var feed = $("#activity-feed"); if (!feed) return;
      normaliseRows(feed);
      syncFeed(feed, false);
      PF.relTime(feed);
      applyActivityFilter();
      var more = $("#activity-more", feed);
      if (lost && more) {
        var next = $("button", more) || $(".feed-more-note", more);
        if (next.tagName !== "BUTTON") next.tabIndex = -1;
        next.focus({ preventScroll: true });
      }
    });
    return true;
  }
  document.addEventListener("htmx:afterRequest", function (e) {
    var d = e.detail, elt = d.elt;
    if (!elt.closest || !elt.closest("#activity-more") || (!d.failed && d.xhr.status)) return;
    elt.textContent = "Retry";
    var more = elt.closest("#activity-more"), note = $(".feed-more-note", more);
    more.setAttribute("data-failed", "");   // moreNote keeps this until a load works
    if (note) note.textContent = "Couldn't load older activity.";
  });

  // ── activity filters ────────────────────────────────────────────────────
  var actAtt = "all", actCat = "all";
  function applyActivityFilter() {
    var feed = $("#activity-feed"); if (!feed) return;
    normaliseRows(feed);
    var rows = $$(".feed-row", feed), shown = 0;
    rows.forEach(function (r) {
      var att = r.dataset.att;
      var okAtt = actAtt === "all" || (actAtt === "attention" ? att === "action" || att === "heads_up" : att === actAtt);
      var okCat = actCat === "all" || r.dataset.cat === actCat;
      r.hidden = !(okAtt && okCat);
      if (!r.hidden) shown++;
    });
    // A fold shows while its rows do (they share one category and level).
    $$(".feed-fold", feed).forEach(function (f) { f.hidden = !$(".feed-row:not([hidden])", f); });
    // A day heading shows only while one of its rows does.
    $$(".feed-day", feed).forEach(function (d) {
      var any = false;
      for (var n = d.nextElementSibling; n && !n.classList.contains("feed-day"); n = n.nextElementSibling) {
        if (isRowish(n) && !n.hidden) { any = true; break; }
      }
      d.hidden = !any;
    });
    // Its own class: prependFeeds removes .feed-empty when live rows arrive.
    var none = $(".feed-nomatch", feed);
    if (rows.length && !shown) {
      if (!none) { none = document.createElement("div"); none.className = "feed-nomatch"; none.textContent = "No activity matches this filter."; feed.appendChild(none); }
      none.hidden = false;
    } else if (none) none.hidden = true;
  }

  // ── settings: private-key check (client-only, instant) ─────────────────
  function keyState(v) {
    var body = (v || "").trim().replace(/^0[xX]/, "");
    if (!body.length) return "empty";
    if (!/^[0-9a-fA-F]*$/.test(body)) return "invalid";
    if (body.length < 64) return "partial";
    return body.length === 64 ? "complete" : "invalid";
  }
  function onKeyInput(el) {
    var st = keyState(el.value), status = $("#wallet-detect-status"), wrap = $("#wallet-field-wrap");
    if (st !== "complete" && wrap) { wrap.className = "pf-collapse"; }
    if (!status) return;
    if (st === "empty" || st === "partial") status.innerHTML = "";
    else if (st === "invalid") status.innerHTML = '<div class="help" style="color:var(--ask)">That isn\'t a valid private key (64 hex characters).</div>';
    else {
      status.innerHTML = '<div class="help">Looking up your Polymarket wallet on-chain…</div>';
      // Only a complete 64-hex key is sent to the server for wallet detection (htmx
      // listens for this event; a partial key never leaves the browser).
      el.dispatchEvent(new CustomEvent("pf-key-complete", { bubbles: true }));
    }
  }

  // ── market view ─────────────────────────────────────────────────────────
  var MV = null;

  function mvInit() {
    var root = $("#mv"); if (!root) return;
    MV = {
      root: root,
      slug: root.dataset.slug,
      side: parseInt(root.dataset.side, 10) || 0,
      minShares: num(root.dataset.minShares) || 0,
      maxSpread: num(root.dataset.maxSpread) || 0, // cents
      tickC: num(root.dataset.tick) || 1,           // cents
      group: "",
      range: "1w",
      es: null,
      // The stream has sent the shown outcome's ladder (another outcome's
      // doesn't count: it says nothing about the one on screen).
      gotEvent: false,
      // The 8 s wait for the shown outcome's first ladder before polling.
      watchdog: null,
      poll: null,
      scrolled: false,
      book: null,
      bookPointers: new Map(),
      pendingBook: null,
      // The live stream's latest ladder per outcome ({ html, group } by side),
      // so a Yes/No switch shows the other side at once. Emptied whenever the
      // stream stops. The hub can lose its books without a new ladder, so a
      // switch that uses one also refreshes it over REST.
      ladders: {},
      // How many ladders the stream has sent per outcome, ever (never reset):
      // a REST reply started before the latest one is older, so it is dropped.
      ladderSeq: {},
      // The outcome the price chart on screen is for; null until the first
      // chart lands (the page starts with a skeleton).
      chartSide: null,
      // The owner last typed shares while no bid was picked (USD couldn't follow).
      sharesFirst: false
    };
    // What the ladder on screen shows: the server renders the page's side at
    // the raw tick; later swaps say which side and grouping they were asked for.
    MV.shown = { side: MV.side, group: "" };
    mvHoldBook($("#book"));
    var g = pref("pf-group", "");
    if (g && $('#group button[data-group="' + g + '"]')) { MV.group = g; mvSyncGroup(); }
    $("#price").addEventListener("input", function () { mvSyncShares(); mvUpdate(); });
    $("#order_size").addEventListener("input", function () { MV.sharesFirst = false; mvSyncShares(); mvUpdate(); });
    $("#order_shares").addEventListener("input", function () { MV.sharesFirst = !(priceP() > 0); mvSyncUsd(); mvUpdate(); });
    mvReadBook();
    mvCenterBook();
    mvSyncShares();
    mvUpdate(true);
    if (MV.group) mvFetchBook();
    // Keep keyboard focus when the panel is refreshed from under it (htmx
    // restores focus by id, so only a vanished element needs help).
    var posFocus = null;
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      if (e.target.id !== "your-position") return;
      var a = document.activeElement;
      // Focus on the container itself (where Remove's confirm parks it) has no
      // element to restore: "" means "find it a new home after the swap".
      posFocus = e.target.firstElementChild && e.target.contains(a) ? (a !== e.target && a.id) || "" : null;
    });
    document.body.addEventListener("htmx:afterSwap", function (e) {
      if (e.target.id !== "your-position") return;
      mvDupNote();
      var had = posFocus; posFocus = null;
      if (had === null || (had && document.getElementById(had))) return;
      if (!e.target.firstElementChild) {
        // The last leg was removed: carry focus on to the order form below.
        var form = $("#order-form").closest("section");
        form.setAttribute("tabindex", "-1"); form.focus({ preventScroll: true });
      } else {
        // An extended leg loses its Extend button: land on its Edit button.
        var alt = had && document.getElementById(had.replace(/-extend$/, "-edit"));
        (alt || e.target).focus({ preventScroll: true });
      }
    });
  }

  function decimals(x) { var s = String(x); var i = s.indexOf("."); return i < 0 ? 0 : s.length - i - 1; }
  function fmtC(c) { return (Math.round(c / MV.tickC) * MV.tickC).toFixed(decimals(MV.tickC)); }
  // Cents that can fall between ticks (a distance, a chart point): the tick's
  // decimals plus only the digits (to 0.001¢) needed to be exact.
  function fmtD(c) {
    var s = String(Math.round(c * 1000) / 1000), d = MV ? decimals(MV.tickC) : 0;
    return decimals(s) >= d ? s : (+s).toFixed(d);
  }
  function priceP() { return num($("#price").value) / 100; }   // price units
  // The bid box is empty (not mistyped: a number box reads "" for "abc" too).
  function mvNoBid() { var el = $("#price"); return el.value === "" && !el.validity.badInput; }
  function both() { return $("#f-sides").value === "both"; }

  // Shares as the engine places them: 2 decimals, half to even (Rust's round_dp).
  function shares2(x) {
    var y = x * 100, f = Math.floor(y);
    if (Math.abs(y - f - 0.5) < 1e-9) return (f % 2 === 0 ? f : f + 1) / 100;
    return Math.round(y) / 100;
  }
  // The shares box is this side's order: in Both sides mode that's half the
  // size (the other half goes to the other outcome), so it says whose shares.
  function mvSharesLabel() {
    var suf = $("#shares-suf"), label = mvSideButton().dataset.label;
    if (suf) suf.textContent = both() && label ? label + " shares" : "shares";
  }
  function mvSyncShares() {
    var p = priceP();
    // Shares typed before a bid was picked are the size the owner meant: the
    // USD follows them (also while a price is typed digit by digit) until the
    // owner edits the USD, or the shares with a bid picked.
    if (MV.sharesFirst) {
      if (num($("#order_shares").value) > 0) { if (p > 0) mvSyncUsd(); mvSharesLabel(); return; }
      MV.sharesFirst = false;
    }
    var usd = num($("#order_size").value), per = both() ? usd / 2 : usd;
    $("#order_shares").value = p > 0 && usd > 0 ? Math.round(per / p) : "";
    mvSharesLabel();
  }
  function mvSyncUsd() {
    var p = priceP(), sh = num($("#order_shares").value), k = both() ? 2 : 1;
    // Round up to the cent: rounding down would buy slightly fewer shares than
    // typed (108 × 21.9¢ = $23.652 → $23.65 → 107.99), missing a share minimum.
    if (p > 0 && sh > 0) $("#order_size").value = (k * Math.ceil(Math.round(sh * p * 1e6) / 1e4) / 100).toFixed(2);
  }

  function mvReadBook() {
    var d = MV.shown ? $("#book-data") : null;
    MV.book = d ? { bb: num(d.dataset.bb), ba: num(d.dataset.ba), mid: num(d.dataset.mid) } : null;
    $("#zone-bounds").textContent = d ? d.dataset.blo + "–" + d.dataset.bhi + "¢" : "—";
    $("#zone-liq").textContent = d ? d.dataset.usdc : "—";
  }

  // Polymarket scoring: ((v − s) / v)², s = distance from mid in cents.
  function weight(mid, p) {
    if (!(MV.maxSpread > 0) || !(p > 0)) return 0;
    var s = Math.abs(mid - p) * 100;
    if (s >= MV.maxSpread) return 0;
    var r = (MV.maxSpread - s) / MV.maxSpread; return r * r;
  }
  function singleOk(mid) { return mid >= 0.1 && mid <= 0.9; }
  function effective(mid, a, b) {
    var lo = Math.min(a, b == null ? 0 : b), hi = Math.max(a, b == null ? 0 : b);
    return singleOk(mid) ? Math.max(lo, hi / 3) : lo;
  }
  function pct(w) { return Math.round(w * 100) + "%"; }

  // Instant (client-side) reward weight + peg hint.
  function mvUpdate(skipPreview) {
    var p = priceP(), usd = num($("#order_size").value), b = MV.book;
    var box = $("#score"), val = $("#score-val"), bar = $("#score-bar"), why = $("#score-why");
    var reasons = [], eff = 0;

    if (!(MV.maxSpread > 0)) {
      box.className = "score bad"; val.textContent = "—"; bar.style.width = "0";
      why.textContent = "No reward program on this market.";
    } else if (!b || !(b.mid > 0) || !(p > 0) || !(usd > 0)) {
      box.className = "score"; val.textContent = "—"; bar.style.width = "0";
      why.textContent = mvNoBid() ? "Pick a bid to see its reward weight." : "";
    } else {
      var perUsd = both() ? usd / 2 : usd;
      var shares = shares2(perUsd / p);
      var meets = shares >= MV.minShares;
      var w = weight(b.mid, p), thisW = meets ? w : 0, otherW = null;
      // The other leg's price (Both sides): same distance below its own best bid.
      var op = both() && b.bb > 0 && b.ba > 0 ? (1 - b.ba) - (b.bb - p) : 0;
      if (!meets) {
        // What it would take: the minimum in shares at the dearer leg's price.
        var needPer = MV.minShares * Math.max(p, op > 0 ? op : 0);
        reasons.push("needs ≥ " + MV.minShares + " shares" + (both() ? " per side" : "") + " (have " + shares + "): about $" + Math.ceil(needPer * (both() ? 2 : 1)) + (both() ? " in total" : ""));
      }
      if (w === 0) reasons.push(p >= b.mid ? "at or above the midpoint" : "outside the reward zone (±" + MV.maxSpread + "¢)");
      if (b.bb > 0 && p >= b.bb) reasons.push("must sit below the best bid (" + fmtD(b.bb * 100) + "¢)");
      if (both()) {
        if (b.bb > 0 && b.ba > 0) {
          var om = 1 - b.mid, osh = op > 0 ? shares2(perUsd / op) : 0;
          otherW = op > 0 && osh >= MV.minShares ? weight(om, op) : 0;
          if (!(op > 0)) reasons.push("no room below the other side's best bid at this distance");
          else if (otherW === 0) reasons.push("other leg (" + fmtD(op * 100) + "¢) doesn't score");
        } else otherW = 0;
      }
      eff = effective(b.mid, thisW, otherW);
      // (The "one side scores a third" note is in the preview below; only the
      // case that explains a 0% is repeated here.)
      if (!both() && !singleOk(b.mid)) reasons.push("one-sided earns 0 while mid is under 10¢ / over 90¢");
      var tone = eff >= 0.4 ? "ok" : eff > 0 ? "warn" : "bad";
      box.className = "score " + tone;
      val.textContent = pct(eff);
      bar.style.width = Math.min(100, eff * 100) + "%";
      why.textContent = reasons.length ? reasons.join(" · ") : both() ? "Inside the zone, two-sided, above the size minimum." : "Inside the zone and above the size minimum.";
    }
    // Start's "required" check names what's missing. Cleared as soon as a bid
    // is picked, also when a book click sets it (which fires no input event).
    var priceEl = $("#price");
    priceEl.setCustomValidity(mvNoBid() ? "Pick a bid: type a price or click a bid in the book." : "");
    var hint = $("#peg-hint");
    if (hint) hint.textContent = b && b.bb > 0 && p > 0 && p < b.bb ? "follows " + fmtD((b.bb - p) * 100) + "¢ below best bid" : "";
    // A pasted bid's warning is about that bid on that side only.
    var pw = $("#paste-bid-warning");
    if (pw) pw.hidden = priceEl.value !== pw.dataset.bid || String(MV.side) !== pw.dataset.side;
    mvMarkBid();
    mvDupNote();
    if (!skipPreview) { var pv = $("#placement-preview"); if (pv && window.htmx) htmx.trigger(pv, "pf:preview"); }
  }

  // "You already farm Yes here": starting again would add a second leg on the
  // same outcome. Which outcomes you farm comes from the panel above the form
  // (#position-panel, refreshed every 5s and after every change).
  function mvDupNote() {
    var note = $("#dup-note"); if (!note) return;
    var panel = $("#position-panel");
    var farmed = panel && panel.dataset.farmed ? panel.dataset.farmed.split(",") : [];
    var picked = both() ? $$("#side-toggle button") : [$('#side-toggle button[data-side="' + MV.side + '"]')];
    var dup = picked.filter(function (b) { return b && b.dataset.token && farmed.indexOf(b.dataset.token) >= 0; })
      .map(function (b) { return b.dataset.label; });
    note.hidden = !dup.length;
    note.textContent = !dup.length ? "" :
      "You already farm " + dup.join(" and ") + " here. Starting adds " +
      (dup.length > 1 ? "a second leg on each" : "a second " + dup[0] + " leg") +
      "; to change the one you have, use Edit above.";
  }

  // Show the price in the form on the bid ladder: its level is outlined, or a
  // marker line sits where the bid would go when nobody bids that price.
  function mvMarkBid() {
    var side = $("#book .book-side.bids"); if (!side) return;
    $$(".book-row.picked", side).forEach(function (r) { r.classList.remove("picked"); });
    var old = $(".pick-line", side); if (old) old.remove();
    // Right after a Yes/No switch the other outcome's ladder is still on screen.
    if (!MV.shown || MV.shown.side !== MV.side) return;
    var p = priceP(), b = MV.book;
    if (!(p > 0) || !b || (b.bb > 0 && p > b.bb)) return;   // only where a bid can rest
    var rows = $$(".book-row.bid", side); if (!rows.length) return;
    var tick = function (x) { return Math.round(x * 100 / MV.tickC); };
    // With price grouping on, a bid's row is its bucket, floored like the
    // server does it (market_data::build_ladder).
    var per = Math.max(1, tick(num(MV.shown.group) || 0)), want = Math.floor(tick(p) / per) * per, before = null;
    for (var i = 0; i < rows.length; i++) {
      var t = tick(num(rows[i].dataset.price));
      if (t === want) { rows[i].classList.add("picked"); return; }
      if (t < want) { before = rows[i]; break; }   // bids run best (highest) first
    }
    var line = document.createElement("div");
    line.className = "book-row pick-line";
    var px = document.createElement("span"); px.className = "px"; px.textContent = fmtC(p * 100) + "¢";
    var tag = document.createElement("span"); tag.className = "pick-tag"; tag.textContent = before ? "your bid · no orders here yet" : "your bid · below the levels shown";
    line.appendChild(px); line.appendChild(tag);
    side.insertBefore(line, before);
  }

  // Centre the ladder on the spread. The spread row is position:sticky, so its
  // offsetTop is where it's stuck, not where it sits — anchor on the bids block.
  function mvCenterBook() {
    var b = $("#book"), bids = b && $(".book-side.bids", b);
    if (b && bids) b.scrollTop = Math.max(0, bids.offsetTop - b.clientHeight / 2);
  }

  function mvClearBookPointers() {
    MV.bookPointers.forEach(function (timer) { clearTimeout(timer); });
    MV.bookPointers.clear();
  }

  function mvHoldBook(book) {
    var pointers = MV.bookPointers;
    function flush() {
      var pending = MV.pendingBook;
      if (pointers.size || !pending) return;
      MV.pendingBook = null;
      mvSwapBook(pending.html, pending.shown);
    }
    function release(id) {
      clearTimeout(pointers.get(id));
      if (pointers.delete(id)) flush();
    }
    function releaseAfter(id, delay) {
      clearTimeout(pointers.get(id));
      pointers.set(id, setTimeout(function () { release(id); }, delay));
    }
    book.addEventListener("pointerdown", function (e) {
      if (e.button !== 0) return;
      clearTimeout(pointers.get(e.pointerId));
      pointers.set(e.pointerId, null);
    });
    book.addEventListener("pointerleave", function (e) {
      // Releasing implicit touch capture can send a leave before the click.
      if (pointers.get(e.pointerId) === null) release(e.pointerId);
    });
    document.addEventListener("pointerup", function (e) {
      if (!pointers.has(e.pointerId)) return;
      // Touch and pen clicks can arrive after this event's task has ended.
      releaseAfter(e.pointerId, e.pointerType === "touch" || e.pointerType === "pen" ? 400 : 0);
    }, true);
    document.addEventListener("pointercancel", function (e) { release(e.pointerId); }, true);
    document.addEventListener("click", function (e) {
      if (pointers.get(e.pointerId)) releaseAfter(e.pointerId, 0);
    });
    window.addEventListener("blur", function () { mvClearBookPointers(); flush(); });
  }

  function mvPatchRows(side, incoming) {
    var pick = $(".pick-line", side); if (pick) pick.remove();
    var old = new Map(), anchor = null;
    for (var current = side.firstElementChild; current; current = current.nextElementSibling) old.set(current.dataset.price, current);
    for (var next = incoming.lastElementChild, prev; next; next = prev) {
      prev = next.previousElementSibling;
      var key = next.dataset.price, row = old.get(key) || next;
      old.delete(key);
      if (row !== next) {
        if (row.className !== next.className) row.className = next.className;
        if (!row.isEqualNode(next)) row.replaceChildren.apply(row, next.childNodes);
      }
      if (row.parentNode !== side || row.nextElementSibling !== anchor) side.insertBefore(row, anchor);
      anchor = row;
    }
    old.forEach(function (row) { row.remove(); });
  }

  function mvPatchBook(book, html) {
    var template = document.createElement("template"); template.innerHTML = html;
    var next = template.content;
    if (!$("#book-data", book) || !$("#book-data", next)) { book.replaceChildren(next); return; }
    ["#book-data", "#book-spread"].forEach(function (sel) {
      var old = $(sel, book), fresh = $(sel, next);
      if (!old.isEqualNode(fresh)) old.replaceWith(fresh);
    });
    mvPatchRows($(".book-side.asks", book), $(".book-side.asks", next));
    mvPatchRows($(".book-side.bids", book), $(".book-side.bids", next));
  }

  // `shown` is the side and grouping the ladder was asked for. A reply asked
  // before a Yes/No or grouping switch can land after it (a slow REST reply):
  // it would put the other outcome's ladder under this one, so it is dropped.
  function mvSwapBook(html, shown) {
    var b = $("#book"); if (!b || streamsOff) return;
    if (shown.side !== MV.side || shown.group !== MV.group) return;
    if (MV.bookPointers.size) { MV.pendingBook = { html: html, shown: shown }; return; }
    var wasLoading = !MV.shown;
    MV.shown = shown;
    var top = b.scrollTop;
    mvPatchBook(b, html);
    if (wasLoading) {
      $("#book-title").textContent = mvSideButton().dataset.label;
      mvSetLoading(b, false);
      mvSharesLabel();
    }
    if (MV.scrolled) b.scrollTop = top; else mvCenterBook();
    mvReadBook();
    mvUpdate(true);
  }

  function mvLive(state) {
    var el = $("#book-live"); if (!el) return;
    var dot = $(".dot", el), txt = el.lastElementChild;
    dot.className = "dot " + (state === "live" ? "ok" : state === "connecting" ? "idle" : "warn");
    txt.textContent = state === "live" ? "live" : state === "connecting" ? "connecting" : "polling";
  }

  function mvBookParams() { return "slug=" + encodeURIComponent(MV.slug) + "&side=" + MV.side + (MV.group ? "&group=" + encodeURIComponent(MV.group) : ""); }
  function mvAsked() { return { side: MV.side, group: MV.group }; }
  var BOOK_FETCH_TIMEOUT_MS = 15000;
  // An HTTP error isn't a ladder. Leave the stream/poll fallback to replace it.
  // A reply that lands after a newer stream ladder for its outcome would put an
  // older book back, so it is dropped.
  function mvFetchBook(ctrl) {
    var asked = mvAsked(), seq = MV.ladderSeq[asked.side] || 0;
    ctrl = ctrl || new AbortController();
    var giveUp = setTimeout(function () { ctrl.abort(); }, BOOK_FETCH_TIMEOUT_MS);
    return fetchFragmentResponse("/markets/view/book?" + mvBookParams(), ctrl.signal).then(function (r) {
      if (r.ok) return r.text().then(function (h) {
        if ((MV.ladderSeq[asked.side] || 0) === seq) mvSwapBook(h, asked);
      });
    }).catch(function () {}).finally(function () { clearTimeout(giveUp); });
  }

  // REST polling while the live book is down, one request at a time: the next
  // poll is due 3 s after the last one settled, so a slow server never gets a
  // pile of them holding the browser's few connections per host. Stopping aborts
  // the one in flight. At most one chain: the stream's error handler runs again
  // on every failed reconnect.
  function mvStartPolling() {
    if (!MV.poll) { MV.poll = { timer: null, ctrl: null }; mvPollLater(MV.poll); }
    mvLive("polling");
  }
  function mvPollLater(poll) {
    poll.timer = setTimeout(function () {
      var ctrl = (poll.ctrl = new AbortController());
      mvFetchBook(ctrl).then(function () {
        if (MV.poll === poll) mvPollLater(poll);
      });
    }, 3000);
  }
  function mvStopPolling() {
    if (!MV.poll) return;
    clearTimeout(MV.poll.timer);
    if (MV.poll.ctrl) MV.poll.ctrl.abort();
    MV.poll = null;
  }

  // Live book over SSE. While the shown outcome's book is down (its ladder not
  // in within 8 s of connecting or of switching to it, or a stream error, also
  // after it has worked) poll over REST; its next ladder from the stream stops
  // that. The stream sends every outcome's ladder (`ladder` events, {side,
  // html}); each is kept in MV.ladders for a switch, and the shown one's is
  // swapped in.
  function mvConnect() {
    if (MV.es) MV.es.close();
    mvStopPolling();
    MV.gotEvent = false;
    MV.ladders = {};
    clearTimeout(MV.watchdog);
    mvLive("connecting");
    if (!window.EventSource) { mvStartPolling(); return; }
    var group = MV.group, es = (MV.es = new EventSource("/markets/view/book/stream?" + mvBookParams()));
    es.addEventListener("ladder", function (e) {
      if (MV.es !== es) return;
      var d = JSON.parse(e.data);
      MV.ladders[d.side] = { html: d.html, group: group };
      MV.ladderSeq[d.side] = (MV.ladderSeq[d.side] || 0) + 1;
      if (d.side !== MV.side) return;
      mvShownLive();
      mvSwapBook(d.html, { side: d.side, group: group });
    });
    es.onerror = function () {
      if (MV.es !== es) return;
      MV.ladders = {};
      mvStartPolling();
    };
    mvArmWatchdog();
  }

  // Poll if the stream hasn't sent the shown outcome's ladder within 8 s.
  function mvArmWatchdog() {
    clearTimeout(MV.watchdog);
    var es = MV.es;
    MV.watchdog = setTimeout(function () { if (!MV.gotEvent && MV.es === es) mvStartPolling(); }, 8000);
  }

  // The stream has the shown outcome's ladder: its book is live.
  function mvShownLive() {
    MV.gotEvent = true;
    clearTimeout(MV.watchdog);
    mvStopPolling();
    mvLive("live");
  }

  function mvDisconnect() {
    if (MV.es) { MV.es.close(); MV.es = null; }
    MV.ladders = {};
    clearTimeout(MV.watchdog);
    mvStopPolling();
  }

  function mvSyncGroup() { $$("#group button").forEach(function (b) { b.classList.toggle("selected", b.dataset.group === MV.group || (!MV.group && b === $("#group button"))); }); }
  function mvSetGroup(g) {
    if (g !== MV.group) MV.pendingBook = null;
    MV.group = g; setPref("pf-group", g); mvSyncGroup(); mvFetchBook(); mvConnect();
  }

  function mvLoadChart() {
    if (window.htmx) htmx.ajax("GET", "/markets/view/chart?slug=" + encodeURIComponent(MV.slug) + "&side=" + MV.side + "&range=" + MV.range, "#chart").catch(function () {});
  }
  function mvCurrentChart(d) {
    if (!MV || d.target.id !== "chart") return false;
    var asked = new URL(d.pathInfo.requestPath, location.href).searchParams;
    return asked.get("side") === String(MV.side) && asked.get("range") === MV.range;
  }
  document.addEventListener("htmx:beforeSwap", function (e) {
    var d = e.detail;
    if (d.shouldSwap && d.target.id === "chart" && !mvCurrentChart(d)) d.shouldSwap = false;
  });
  document.addEventListener("htmx:afterSwap", function (e) {
    if (!MV || e.target.id !== "chart") return;
    MV.chartSide = MV.side;
    $("#chart-title").textContent = mvSideButton().dataset.label;
  });
  // A failed range change keeps the chart on screen; a failed side switch
  // must not leave the other outcome's chart up, so it says so instead.
  ["htmx:responseError", "htmx:sendError", "htmx:timeout"].forEach(function (type) {
    document.addEventListener(type, function (e) {
      var d = e.detail;
      if (!mvCurrentChart(d) || MV.chartSide === MV.side) return;
      MV.chartSide = MV.side;
      $("#chart-title").textContent = mvSideButton().dataset.label;
      d.target.textContent = "Couldn't load the price chart. Select a range to retry.";
    });
  });

  function mvSideButton() { return $('#side-toggle button[data-side="' + MV.side + '"]'); }
  function mvSetLoading(panel, loading) {
    panel.inert = loading;
    panel.style.opacity = loading ? "0.5" : "";
    if (loading) panel.setAttribute("aria-busy", "true");
    else panel.removeAttribute("aria-busy");
  }

  function mvSelectSide(i) {
    var changed = i !== MV.side;
    MV.side = i;
    $("#f-side").value = i;
    var btn = mvSideButton();
    $$("#side-toggle button").forEach(function (b) { b.classList.toggle("selected", b === btn); });
    // A picked bid was a price on the other outcome's book: start this one
    // unpicked, with its own suggestion as the hint.
    if (changed) {
      MV.shown = null;
      MV.pendingBook = null;
      mvReadBook();
      $("#price").value = "";
      if (btn) $("#price").placeholder = btn.dataset.defaultPrice || "";
    }
    MV.scrolled = false;
    // The stream's ladder for this outcome when it holds one: shown at once.
    // Without one, the stream has this long to send it before polling starts.
    var held = MV.ladders[i];
    if (held && held.group === MV.group) {
      mvSwapBook(held.html, mvAsked());
      if (changed) mvShownLive();
    } else if (changed && MV.es) {
      MV.gotEvent = false;
      if (!MV.poll) mvLive("connecting");
      mvArmWatchdog();
    }
    // Either way one REST read: it brings a held ladder up to date too (the
    // hub can lose a book without a new ladder). It is dropped if the owner
    // has switched again by the time it lands.
    mvFetchBook();
    if (!MV.shown) {
      $("#book-title").textContent = "Loading " + btn.dataset.label + "…";
      mvSetLoading($("#book"), true);
    }
    // The chart on screen stays until this outcome's lands.
    mvLoadChart();
    mvSyncShares(); mvUpdate();
  }

  function mvSetMode(m) {
    $("#f-sides").value = m;
    mvSyncShares();
    $$("#mode-toggle button").forEach(function (b) { b.classList.toggle("selected", b.dataset.mode === m); });
    $("#split-note").hidden = m !== "both";
    mvUpdate();
  }


  // ── minimizable panels (market page: Trades, Top holders) and the sidebar ─
  // The set lives in localStorage ("pf-collapsed", space-separated keys) and on
  // <html data-collapsed>, which theme.js restores before first paint and the
  // CSS reads. A minimized panel's first fetch is held until it is opened.
  function collapsedKeys() { return (document.documentElement.dataset.collapsed || "").split(" ").filter(Boolean); }
  function isCollapsed(key) { return collapsedKeys().indexOf(key) >= 0; }
  function syncCollapseButtons() {
    $$(".collapse-btn[data-key]").forEach(function (b) {
      var shut = isCollapsed(b.dataset.key), name = b.getAttribute("aria-label").replace(/^(Minimize|Expand) /, "");
      b.setAttribute("aria-expanded", String(!shut));
      b.title = (shut ? "Expand " : "Minimize ") + name;
      b.setAttribute("aria-label", b.title);
    });
    // Its visible label already says Collapse/Expand (CSS), so only the state changes.
    var side = $("#pf-side-toggle");
    if (side) side.setAttribute("aria-expanded", String(!isCollapsed("sidebar")));
    syncSideTip();
  }
  function withKey(keys, key, shut) {
    var rest = keys.filter(function (k) { return k !== key; });
    return (shut ? rest.concat(key) : rest).join(" ");
  }
  function setCollapsed(key, shut) {
    var v = withKey(collapsedKeys(), key, shut);
    if (v) document.documentElement.dataset.collapsed = v; else delete document.documentElement.dataset.collapsed;
    // Only this key changes in storage, applied to the latest stored set: another
    // tab may have folded or opened the others since this page loaded.
    try {
      var saved = withKey((localStorage.getItem("pf-collapsed") || "").split(" ").filter(Boolean), key, shut);
      if (saved) localStorage.setItem("pf-collapsed", saved); else localStorage.removeItem("pf-collapsed");
    } catch (e) {}
    syncCollapseButtons();
    if (!shut) {
      var panel = $('.collapsible[data-key="' + key + '"]');
      var body = panel && $("[data-pending]", panel);
      if (body && window.htmx) { body.removeAttribute("data-pending"); htmx.trigger(body, "pf-load"); }
    }
  }
  document.addEventListener("htmx:beforeRequest", function (e) {
    var panel = e.target.closest && e.target.closest(".collapsible[data-key]");
    if (panel && isCollapsed(panel.dataset.key)) { e.preventDefault(); e.target.setAttribute("data-pending", ""); }
  });

  // Keep the loaded rows when changing sort or replacing the Load more row.
  function sortTrades() {
    var body = $("#trades-body"), sort = $('#trade-filters input[name="sort"]:checked');
    if (!body || !sort) return;
    var rows = $$("tr[data-usd]", body);
    rows.sort(function (a, b) {
      return (sort.value === "biggest" && b.dataset.usd.localeCompare(a.dataset.usd)) ||
        Number(b.dataset.timestamp) - Number(a.dataset.timestamp);
    });
    var more = $("#trades-more", body);
    rows.forEach(function (row) { body.insertBefore(row, more); });
  }
  document.addEventListener("change", function (e) {
    if (e.target.matches('#trade-filters input[name="sort"]')) sortTrades();
  });
  document.addEventListener("htmx:afterSwap", function (e) {
    var id = e.detail.target.id;
    if (id === "mv-trades" || (id === "trades-more" && e.target === e.target.parentElement.lastElementChild)) sortTrades();
  });
  document.addEventListener("htmx:afterRequest", function (e) {
    var d = e.detail, elt = d.elt;
    if (!d.failed && d.xhr.status) return;
    if (elt.id === "trades-more-button") elt.textContent = "Retry";
    if (elt.id === "trade-filters") {
      // The old rows are still displayed; leave the local sort untouched.
      $$(".trade-filter", elt).forEach(function (input) { input.checked = input.defaultChecked; });
    }
    if (elt.id === "mv-trades") {
      $("#trades-first-loading", elt).hidden = true;
      $("#trades-first-error", elt).hidden = false;
    }
  });

  // ── market page on a phone (below 1024 px) ──────────────────────────────
  // What the phone layout (assets/phone.css) can't do in CSS. None of
  // it sends a request or changes what the order form holds, and every
  // listener lives as long as the page it is on.
  // 1. The pick bar under the book repeats the bid in the form and its reward
  //    weight, as mvUpdate last wrote them, and its link goes to the form.
  // 2. A finger on the price chart reads the point under it (chartHover draws
  //    it), and the readout stays when the finger lifts, until a touch
  //    elsewhere or a scroll, as on the rewards chart.
  // 3. A refresh of "You're farming this", which sits above the book here and
  //    can grow, waits while a finger holds the book.
  // 4. The trades' filter rail keeps its sideways scroll when a filter reloads
  //    the list, which redraws the rail.
  function initMarketPhone() {
    if (!MV) return;
    var bar = $("#book-pick"), score = $("#score"), price = $("#price");
    if (bar && score && price) {
      var bid = $("#book-pick-bid"), weight = $("#book-pick-weight");
      var syncPick = function () {
        if (!PHONE.matches) return;
        var has = price.value !== "";
        bar.classList.toggle("has-bid", has);
        ["ok", "warn", "bad"].forEach(function (tone) { bar.classList.toggle(tone, has && score.classList.contains(tone)); });
        bid.textContent = has ? price.value + "¢" : "";
        weight.textContent = has ? $("#score-val").textContent : "";
      };
      // mvUpdate writes the weight on every change of the bid, the size, the
      // mode and the book, also when a tapped bid sets the price (no input event).
      new MutationObserver(syncPick).observe(score, { childList: true, subtree: true });
      PHONE.addEventListener("change", syncPick);
      syncPick();
      var panel = $("#order-panel"), jumpedAt = -SETTLE_MS;
      bar.addEventListener("click", function (e) {
        if (!e.target.closest("a")) return;
        // Scrolled to here, not followed: a #hash would make Back take two presses.
        e.preventDefault();
        panel.setAttribute("tabindex", "-1");
        panel.focus({ preventScroll: true });
        panel.scrollIntoView({ block: "start" });
        jumpedAt = performance.now();
      });
      // The jump puts the form under the finger that made it, and the second
      // tap of two could land on Start farming, which asks nothing first. The
      // keyboard (detail 0) is never part of that sequence.
      panel.addEventListener("click", function (e) {
        if (tapTooSoon(e, jumpedAt)) dropTap(e);
      }, true);
    }

    // chartHover shows a point on pointermove and hides it on pointerleave,
    // which a finger sends the moment it lifts: the touch is passed on as a
    // move, and the chart is kept from hearing that leave.
    var pinned = null;
    function unpin() {
      if (!pinned) return;
      var svg = pinned; pinned = null;
      svg.dispatchEvent(new PointerEvent("pointerleave"));
    }
    document.addEventListener("pointerdown", function (e) {
      if (!PHONE.matches) return;
      var svg = e.target.closest ? e.target.closest(".chart-svg[data-pts]") : null;
      if (pinned !== svg) unpin();
      if (!svg || e.pointerType === "mouse") return;
      pinned = svg;
      svg.dispatchEvent(new PointerEvent("pointermove", { clientX: e.clientX, clientY: e.clientY }));
    });
    document.addEventListener("pointerleave", function (e) {
      if (pinned && e.target === pinned && e.isTrusted && e.pointerType !== "mouse") e.stopPropagation();
    }, true);
    // The page took the gesture: a scroll, whichever part of the chart it began on.
    document.addEventListener("pointercancel", unpin, true);
    PHONE.addEventListener("change", unpin);
    // Another range or outcome replaced the chart, and its readout with it.
    var chart = $("#chart");
    if (chart) new MutationObserver(function () { if (pinned && !pinned.isConnected) pinned = null; }).observe(chart, { childList: true });

    // The panel's next poll brings what this one would have. The answer to a
    // Pause, Resume or Remove is not a refresh and is always shown.
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      var d = e.detail;
      if (PHONE.matches && d.target.id === "your-position" && MV.bookPointers.size && isBackgroundRefresh(d.requestConfig)) d.shouldSwap = false;
    });

    var railLeft = 0;
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      if (e.target.id !== "mv-trades") return;
      var rail = PHONE.matches && $("#trade-filters");
      railLeft = rail ? rail.scrollLeft : 0;
    });
    document.body.addEventListener("htmx:afterSwap", function (e) {
      var rail = e.target.id === "mv-trades" && railLeft && $("#trade-filters");
      if (rail) rail.scrollLeft = railLeft;
    });
  }

  // ── price chart hover readout ─────────────────────────────────────────────
  // The server embeds each plotted point ("unix,cents") on the SVG; pointer or
  // arrow keys pick the nearest one and show a line, a dot and its price/time.
  function chartHover(root) {
    $$(".chart-svg[data-pts]", root).forEach(function (svg) {
      if (svg._pfHover) return;
      svg._pfHover = true;
      var pts = svg.getAttribute("data-pts").split(";").map(function (s) { var a = s.split(","); return { t: +a[0], c: +a[1] }; })
        .filter(function (p) { return isFinite(p.t) && isFinite(p.c); });
      if (pts.length < 2) return;
      var lo = num(svg.dataset.lo), hi = num(svg.dataset.hi), H = num(svg.dataset.h), pad = num(svg.dataset.pad);
      var wrap = svg.parentElement, idx = -1;
      var vline = document.createElement("div"); vline.className = "chart-vline"; vline.hidden = true;
      var dot = document.createElement("div"); dot.className = "chart-dot"; dot.hidden = true;
      var tip = document.createElement("div"); tip.className = "chart-tip"; tip.hidden = true; tip.setAttribute("role", "status");
      wrap.append(vline, dot, tip);
      var allTime = MV && MV.range === "all";
      function show(i) {
        idx = Math.max(0, Math.min(pts.length - 1, i));
        var p = pts[idx], r = svg.getBoundingClientRect(), w = wrap.getBoundingClientRect();
        var x = r.left - w.left + idx / (pts.length - 1) * r.width;
        var yv = pad + (1 - (p.c / 100 - lo) / (hi - lo)) * (H - 2 * pad);
        var y = r.top - w.top + yv / H * r.height;
        var when = new Date(p.t * 1000).toLocaleString(undefined, allTime
          ? { year: "numeric", month: "short", day: "numeric" }
          : { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
        tip.textContent = fmtD(p.c) + "¢ · " + when;
        vline.style.left = x + "px"; vline.style.top = (r.top - w.top) + "px"; vline.style.height = r.height + "px";
        dot.style.left = x + "px"; dot.style.top = y + "px";
        vline.hidden = dot.hidden = tip.hidden = false;
        // Keep the label inside the chart: flip to the left of the line near the right edge.
        var tw = tip.offsetWidth, left = x + 10;
        if (left + tw > w.width) left = x - 10 - tw;
        tip.style.left = Math.max(0, left) + "px";
        tip.style.top = Math.max(0, Math.min(y - 30, r.height - 24)) + "px";
      }
      function hide() { vline.hidden = dot.hidden = tip.hidden = true; }
      svg.addEventListener("pointermove", function (e) {
        var r = svg.getBoundingClientRect();
        show(Math.round((e.clientX - r.left) / r.width * (pts.length - 1)));
      });
      svg.addEventListener("pointerleave", hide);
      svg.addEventListener("blur", hide);
      svg.addEventListener("keydown", function (e) {
        var last = pts.length - 1, next;
        if (e.key === "Home") next = 0;
        else if (e.key === "End") next = last;
        else if (e.key === "ArrowLeft") next = idx < 0 ? last : idx - 1;
        else if (e.key === "ArrowRight") next = idx < 0 ? 0 : idx + 1;
        else { if (e.key === "Escape") hide(); return; }
        e.preventDefault();
        show(next);
      });
    });
  }

  // ── rewards charts (Today / 7D / 30D / All) ─────────────────────────────────
  // The server draws every range, and in each a plot per mode: per day (per
  // week), running total and, on 30D, bars; Today has one plot, accrued so far
  // (src/web/rewards_chart.rs). This
  // shows the ones picked, remembers every pick in this browser, shows the
  // prior periods asked for, keeps the Now point with the KPI row's figure,
  // and reads the points (`.rc-pt`, placed at percentages of their SVG) under
  // the pointer, a finger or the arrow keys. The charts arrive by htmx, and
  // the picks are applied in the same task as the swap: no flash of defaults.
  var rcTablesOpen = {};   // surface → "Show as table" open, kept across polls and redraws
  // Picks made on this page apply even when the browser won't store them
  // (storage off or full): storing is best-effort.
  var rcPicks = {};
  function rcPick(key, v) { rcPicks[key] = v; setPref(key, v); }
  // A pick, or `d` when there is none or it isn't one of `allowed`.
  function rcPref(key, allowed, d) {
    var v = Object.prototype.hasOwnProperty.call(rcPicks, key) ? rcPicks[key] : pref(key, d);
    return allowed.indexOf(v) < 0 ? d : v;
  }
  // 7D unless another range was picked (and is drawn: Today needs a wallet).
  function rcRange(rc) {
    var v = rcPref("pf-rc-range-" + rc.dataset.rc, ["today", "7", "30", "all"], "7");
    return $('[data-rc-view="' + v + '"]', rc) ? v : "7";
  }
  // Per day or running total: one pick for every range of a surface.
  function rcMode(rc) { return rcPref("pf-rc-mode-" + rc.dataset.rc, ["per", "total"], "per"); }
  function rcStyle(rc) { return rcPref("pf-rc-style-" + rc.dataset.rc, ["line", "bars"], "line"); }
  // Prior weeks (7D) and prior 30-day periods (30D) are picked apart.
  function rcCompareOn(view) { return rcPref("pf-rc-compare-" + view.dataset.rcView, ["on", "off"], "on") === "on"; }
  function rcBack(view) { return +rcPref("pf-rc-back-" + view.dataset.rcView, ["1", "2", "3", "4"], "1"); }
  // How many prior periods the readout lists: the Overview has no control and
  // names the one just before.
  function rcPriorShown(view) {
    var box = $("[data-rc-compare]", view);
    if (!box) return 1;
    // Off when picked off, or when no prior period could be read (Today).
    if (box.disabled || !rcCompareOn(view)) return 0;
    var buttons = $$('[data-action="rc-prior"]', view), n = Math.min(rcBack(view), Math.max(1, buttons.length));
    // Never a day back that couldn't be read: the nearest further back that
    // could, else the nearest nearer.
    var ok = buttons.filter(function (b) { return !b.hasAttribute("data-unreadable"); }).map(function (b) { return +b.dataset.n; });
    if (ok.length && ok.indexOf(n) < 0) n = ok.filter(function (k) { return k > n; })[0] || ok[ok.length - 1];
    return n;
  }
  function rcPressed(buttons, test) { buttons.forEach(function (b) { b.setAttribute("aria-pressed", String(test(b))); }); }
  // Shows the picked range, and in each range the picked plot and its legend.
  function rcApply(rc) {
    var range = rcRange(rc), mode = rcMode(rc), style = rcStyle(rc), heading = $("[data-rc-heading]", rc);
    rcPressed($$('[data-action="rc-range"]', rc), function (b) { return b.dataset.range === range; });
    $$("[data-rc-view]", rc).forEach(function (v) {
      var bars = style === "bars" && !!$('[data-rc-mode="bars"]', v), want = bars ? "bars" : mode, shown = null;
      var plots = $$("[data-rc-mode]", v);
      v.hidden = v.dataset.rcView !== range;
      // A range with one plot (Today) shows it whatever the mode.
      plots.forEach(function (p) { p.hidden = plots.length > 1 && p.dataset.rcMode !== want; if (!p.hidden) shown = p; });
      rcPressed($$('[data-action="rc-mode"]', v), function (b) { return b.dataset.mode === mode; });
      rcPressed($$('[data-action="rc-style"]', v), function (b) { return b.dataset.style === (bars ? "bars" : "line"); });
      // The bars are per day only.
      $$(".rc-modes", v).forEach(function (s) { s.hidden = bars; });
      $$("[data-rc-legend]", v).forEach(function (l) { l.hidden = (l.dataset.rcLegend === "bars") !== bars; });
      rcSyncPrior(v);
      if (!v.hidden && heading && shown) heading.textContent = shown.dataset.rcTitle;
    });
    $$("details.rc-table", rc).forEach(function (d) { d.open = !!rcTablesOpen[rc.dataset.rc]; });
    $$(".rc-plot", rc).forEach(rcHide);
  }
  function rcSyncPrior(view) {
    var box = $("[data-rc-compare]", view);
    if (!box) return;
    var on = rcCompareOn(view) && !box.disabled, n = rcPriorShown(view);
    box.checked = on;
    $$("[data-prior-n], [data-prior-key]", view).forEach(function (el) {
      el.classList.toggle("rc-off", !on || +(el.dataset.priorN || el.dataset.priorKey) > n);
    });
    $$('[data-action="rc-prior"]', view).forEach(function (b) {
      b.setAttribute("aria-pressed", String(on && +b.dataset.n === n));
      // A day back whose samples couldn't be read stays unavailable.
      b.disabled = !on || b.hasAttribute("data-unreadable");
    });
    // Today: "No samples" for a gap that only days back have, while one is drawn.
    $$("[data-rc-gap-priors]", view).forEach(function (k) {
      k.classList.toggle("rc-off", !on || !k.dataset.rcGapPriors.split(" ").some(function (p) { return +p <= n; }));
    });
  }
  // Shows or hides today so far (its lanes, its points, its key and what a
  // screen reader hears). Nothing happens, an open readout included, unless
  // that changes. The server draws it shown.
  function rcNowShown(rc, on) {
    if ((rc._rcNow !== false) === on) return;
    rc._rcNow = on;
    $$("[data-rc-now-key]", rc).forEach(function (k) { k.classList.toggle("rc-off", !on); });
    $$("[data-rc-lane]", rc).forEach(function (lane) {
      var plot = lane.parentNode;
      lane.classList.toggle("rc-off", !on);
      plot.classList.toggle("has-lane", on);
      rcLabelled(plot, on);
      rcRepoint(plot);
    });
  }
  // The plot's label with what hides (`full` false: its `data-rc-label`).
  function rcLabelled(plot, full) {
    if (plot._rcFull === undefined) plot._rcFull = plot.getAttribute("aria-label");
    plot.setAttribute("aria-label", full ? plot._rcFull : plot.dataset.rcLabel || plot._rcFull);
  }
  // Shows or hides Today's latest reading (its point, label, line and ring,
  // the headline and its key) as rcNowShown does today's figure: hidden
  // while the page's UTC day is ahead of the plot's.
  function rcTodayShown(rc, on) {
    var marks = $$("[data-rc-today-now]", rc), plot = $('[data-rc-view="today"] .rc-plot', rc);
    if (!marks.length || (rc._rcToday !== false) === on) return;
    rc._rcToday = on;
    marks.forEach(function (el) { el.classList.toggle("rc-off", !on); });
    if (!plot) return;
    rcLabelled(plot, on);
    rcRepoint(plot);
  }
  // After a plot's points show or hide: its readout closes, the keyboard
  // starts again from the last point, and a screen reader hears that one.
  // With no point left it is a picture (as Today before its first reading)
  // until one shows again.
  function rcRepoint(plot) {
    rcHide(plot);
    var pts = rcPoints(plot), last = pts[pts.length - 1];
    if (plot._rc) plot._rc.idx = pts.length - 1;
    if (!last) {
      plot.setAttribute("role", "img");
      ["tabindex", "aria-valuemin", "aria-valuemax", "aria-valuenow", "aria-valuetext"].forEach(function (a) { plot.removeAttribute(a); });
      return;
    }
    plot.setAttribute("role", "slider");
    plot.setAttribute("tabindex", "0");
    plot.setAttribute("aria-valuemin", "1");
    plot.setAttribute("aria-valuemax", String(pts.length));
    plot.setAttribute("aria-valuenow", String(pts.length));
    var d = last.el.dataset;
    plot.setAttribute("aria-valuetext", d.name + ", " + d.value + ", " + d.note);
  }
  // The Rewards page's KPI row refreshes every 30 s with today's figure, the
  // UTC day, what has been paid and today's latest reading. When the history
  // chart disagrees (a new day, figure or payout), its Now point hides at
  // once and the chart is drawn again; it shows again only once the two
  // agree, so a slow or failed redraw never shows an old figure as Now. A new
  // reading alone redraws the chart (Today's line) without hiding Now. Each
  // state is asked for once, so a chart that can't agree never loops.
  var rcAsked = "";
  function rcSyncNow(kpis) {
    var mark = $("[data-rc-now]", kpis), box = $(".rw-history"), rc = box && $(".rc", box);
    if (!mark || !rc || !window.htmx) return;
    var m = mark.dataset, lane = $("[data-rc-lane]", rc);
    var stale = rc.dataset.today !== m.day || (m.amount !== undefined && (!lane || lane.dataset.amount !== m.amount)) ||
      (m.paid !== undefined && m.paid !== rc.dataset.paid);
    var behind = m.samples !== undefined && m.samples !== rc.dataset.samples;
    rcNowShown(rc, !stale && m.amount !== undefined && !!lane);
    rcTodayShown(rc, rc.dataset.today === m.day);
    var ask = [m.day, m.amount || "", m.paid || "", m.samples || ""].join(" ");
    if ((stale || behind) && ask !== rcAsked && box.isConnected) {
      rcAsked = ask;
      htmx.ajax("GET", box.getAttribute("hx-get"), { source: box, target: box, swap: "innerHTML" }).catch(function () {});
    }
  }
  function rcPoints(plot) {
    return $$(".rc-pt", plot).filter(function (c) { return !c.closest(".rc-off"); })
      .map(function (c) { return { el: c, x: num(c.dataset.x), y: num(c.dataset.y), svg: c.ownerSVGElement }; });
  }
  // Where each point is, in px from the plot's corner.
  function rcPlace(plot, pts) {
    var box = plot.getBoundingClientRect(), rects = [];
    return pts.map(function (p) {
      var hit = rects.filter(function (r) { return r.svg === p.svg; })[0];
      if (!hit) { hit = { svg: p.svg, r: p.svg.getBoundingClientRect() }; rects.push(hit); }
      return { x: hit.r.left - box.left + p.x / 100 * hit.r.width, y: hit.r.top - box.top + p.y / 100 * hit.r.height, top: hit.r.top - box.top, bottom: hit.r.bottom - box.top };
    });
  }
  function rcHide(plot) {
    if (plot._rc) { plot._rc.active = false; plot._rc.pin = false; }
    $$(".rc-guide, .rc-cursor, .rc-tip", plot).forEach(function (el) { el.hidden = true; });
    plot.classList.remove("rc-reading");
  }
  function rcShow(plot, i) {
    var st = plot._rc, pts = rcPoints(plot);
    if (!pts.length) return;
    st.idx = Math.max(0, Math.min(pts.length - 1, i));
    st.active = true;
    var d = pts[st.idx].el.dataset, notes = [{ t: d.note, c: "" }];
    var prior = d.prior ? d.prior.split("|") : [], view = plot.closest("[data-rc-view]");
    // Where the prior lines are drawn, each readout line carries its line's colour.
    var drawn = !!(view && $("[data-rc-compare]", view));
    prior.slice(0, view ? rcPriorShown(view) : 1).forEach(function (t, k) { if (t) notes.push({ t: t, c: drawn ? "rc-tp p" + (k + 1) : "" }); });
    plot.setAttribute("aria-valuenow", String(st.idx + 1));
    plot.setAttribute("aria-valuemax", String(pts.length));
    plot.setAttribute("aria-valuetext", d.name + ", " + d.value + ", " + notes.map(function (n) { return n.t; }).join(", "));
    var tip = $(".rc-tip", plot), guide = $(".rc-guide", plot), cursor = $(".rc-cursor", plot);
    tip.innerHTML = esc(d.name) + "<b>" + esc(d.value) + "</b>" + notes.map(function (n) { return "<small" + (n.c ? ' class="' + n.c + '"' : "") + ">" + esc(n.t) + "</small>"; }).join("");
    tip.classList.toggle("now", d.kind === "now");
    tip.classList.toggle("gap", d.kind === "gap");
    var at = rcPlace(plot, [pts[st.idx]])[0];
    guide.hidden = cursor.hidden = tip.hidden = false;
    // The readout says it all: the fixed labels would only sit under it.
    plot.classList.add("rc-reading");
    var foot = plot.classList.contains("bars") ? at.y : at.bottom;
    guide.style.left = at.x + "px"; guide.style.top = at.top + "px"; guide.style.height = Math.max(0, foot - at.top) + "px";
    cursor.style.left = at.x + "px"; cursor.style.top = at.y + "px"; cursor.dataset.kind = d.kind;
    var w = tip.offsetWidth, h = tip.offsetHeight, room = plot.clientWidth;
    var left = at.x + 14 + w > room ? at.x - w - 14 : at.x + 14;
    var top = at.y - h - 15 < 0 ? at.y + 15 : at.y - h - 15;
    tip.style.left = Math.max(0, Math.min(left, room - w)) + "px";
    tip.style.top = Math.max(0, Math.min(top, at.bottom - h)) + "px";
  }
  function rcSeek(plot, e) {
    var pts = rcPoints(plot), xs = rcPlace(plot, pts).map(function (p) { return p.x; });
    var x = e.clientX - plot.getBoundingClientRect().left, i = 0;
    while (i + 1 < xs.length && x > (xs[i] + xs[i + 1]) / 2) i++;
    if (!plot._rc.active || plot._rc.idx !== i) rcShow(plot, i);
  }
  function rcBind(plot) {
    if (plot._rc) return;
    plot._rc = { idx: rcPoints(plot).length - 1, active: false, pin: false };
    // A finger pins the readout (it stays after lifting); a mouse shows it while over the plot.
    plot.addEventListener("pointerdown", function (e) {
      plot._rc.pin = e.pointerType !== "mouse";
      try { plot.setPointerCapture(e.pointerId); } catch (err) { /* pointer already gone */ }
      rcSeek(plot, e);
    });
    plot.addEventListener("pointermove", function (e) { if (e.pointerType === "mouse") plot._rc.pin = false; rcSeek(plot, e); });
    plot.addEventListener("pointerleave", function () { if (!plot._rc.pin) rcHide(plot); });
    plot.addEventListener("pointercancel", function () { rcHide(plot); });
    plot.addEventListener("focus", function () { if (plot.matches(":focus-visible") && !plot._rc.active) rcShow(plot, rcPoints(plot).length - 1); });
    plot.addEventListener("blur", function () { rcHide(plot); });
    plot.addEventListener("keydown", function (e) {
      if (e.key === "Escape") { rcHide(plot); return; }
      var st = plot._rc, last = rcPoints(plot).length - 1;
      var next = { ArrowLeft: st.idx - 1, ArrowDown: st.idx - 1, ArrowRight: st.idx + 1, ArrowUp: st.idx + 1, Home: 0, End: last }[e.key];
      if (next === undefined) return;
      e.preventDefault();
      rcShow(plot, next);
    });
  }
  // A readout open while its chart changes size (a resize, a phone turned)
  // moves with its point instead of pointing at another one.
  var rcResize = window.ResizeObserver ? new ResizeObserver(function (entries) {
    entries.forEach(function (en) {
      $$(".rc-plot", en.target).forEach(function (p) { if (p._rc && p._rc.active) rcShow(p, p._rc.idx); });
    });
  }) : null;
  function initRewardsCharts(root) {
    $$(".rc", root).forEach(function (rc) {
      if (rc._rcInit) return;
      rc._rcInit = true;
      rcApply(rc);
      $$(".rc-plot", rc).forEach(rcBind);
      if (rcResize) rcResize.observe(rc);
    });
    var kpis = $("#rewards-kpis");
    if (kpis) { rcSyncNow(kpis); calSyncPaid(kpis); }
  }
  // The Overview card's own poll names the chart it shows: the server answers
  // 204 (nothing to swap) while it is unchanged, instead of sending it again.
  document.addEventListener("htmx:configRequest", function (e) {
    var d = e.detail, elt = d.elt;
    if (!elt || !elt.classList || !elt.classList.contains("ov-rewards")) return;
    var rc = $(".rc[data-key]", elt);
    if (rc) d.parameters.have = rc.dataset.key;
  });
  // A chart is no longer watched once a swap removes it. Not on beforeSwap:
  // a 204 poll or a skipped refresh fires that too, and the chart stays.
  document.addEventListener("htmx:beforeCleanupElement", function (e) {
    var el = e.target;
    if (rcResize && el.classList && el.classList.contains("rc")) rcResize.unobserve(el);
  });
  document.addEventListener("pointerdown", function (e) {
    $$(".rc-plot").forEach(function (p) { if (p._rc && p._rc.pin && !p.contains(e.target)) rcHide(p); });
  });
  document.addEventListener("change", function (e) {
    if (!e.target.matches("[data-rc-compare]")) return;
    var view = e.target.closest("[data-rc-view]");
    if (!view) return;
    rcPick("pf-rc-compare-" + view.dataset.rcView, e.target.checked ? "on" : "off");
    rcSyncPrior(view);
    $$(".rc-plot", view).forEach(rcHide);
  });
  // "toggle" doesn't bubble: listen in the capture phase.
  document.addEventListener("toggle", function (e) {
    var d = e.target;
    if (!d.matches || !d.matches("details.rc-table")) return;
    var rc = d.closest(".rc");
    if (rc) rcTablesOpen[rc.dataset.rc] = d.open;
  }, true);

  // ── payout calendar (Rewards page) ──────────────────────────────────────────
  // The server draws a calendar month, or the last 30 days
  // (src/web/rewards_calendar.rs), with each weekday's lens; picking a day (a
  // click, or Enter on it) only shows its weekday's lens and its own line: no
  // request, no money maths here. Arrow keys, Home and End move between the
  // days. ‹, › and "Latest" load another month by htmx, and "Month" and "30D"
  // the latest month or the last 30 days; the last one asked for wins (hx-sync
  // on the box). The latest month, or the last 30 days, is drawn again when
  // the KPI row says a payout landed.
  var calPicked = "";   // the day picked by hand on the page shown
  // "month" or "30", as shown; "" before the first page, and while there is none.
  function calShown(box) {
    var cal = $(".cal", box);
    return !cal ? "" : cal.dataset.calLast || (cal.dataset.calMonth ? "month" : "");
  }
  // The box's own requests (its first load, a reload) ask for what is shown,
  // or without a page for the one of the two this browser last switched to.
  document.addEventListener("htmx:configRequest", function (e) {
    var box = $("#rewards-calendar");
    if (!box || e.detail.elt !== box) return;
    if ((calShown(box) || rcPref("pf-cal-view", ["month", "30"], "month")) === "30") e.detail.parameters.last = "30";
  });
  function calPick(tile) {
    var cal = tile.closest(".cal"), d = tile.dataset;
    if (!cal) return;
    calPicked = d.date;
    $$(".cal-t", cal).forEach(function (t) {
      var on = t === tile;
      t.setAttribute("aria-pressed", String(on));
      t.tabIndex = on ? 0 : -1;
    });
    $$(".cal-h", cal).forEach(function (h) { h.classList.toggle("on", h.dataset.wd === d.wd); });
    $$("[data-cal-lens]", cal).forEach(function (l) { l.hidden = l.dataset.calLens !== d.wd; });
    $$("[data-cal-row]", cal).forEach(function (r) { r.classList.toggle("on", r.dataset.calRow === d.date); });
    $$("[data-cal-pick]", cal).forEach(function (el) { el.textContent = d[el.dataset.calPick] || ""; });
  }
  document.addEventListener("keydown", function (e) {
    var tile = e.target.closest ? e.target.closest(".cal-t") : null;
    if (!tile) return;
    var tiles = $$(".cal-t", tile.parentNode), i = tiles.indexOf(tile);
    var next = { ArrowLeft: i - 1, ArrowRight: i + 1, ArrowUp: i - 7, ArrowDown: i + 7, Home: 0, End: tiles.length - 1 }[e.key];
    if (next === undefined) return;
    e.preventDefault();
    var to = tiles[next];
    if (!to) return;
    tiles.forEach(function (t) { t.tabIndex = t === to ? 0 : -1; });
    to.focus();
  });
  // A request for the calendar (its first load, a step, or a reload below) is
  // in flight while calBusy. calStep is the step pressed ("month" or "30" on
  // the switch), for afterSwap to keep the focus on; it is cleared once that
  // request ends, whatever came of it, so a later reload never moves the focus.
  var calStep = null, calBusy = false, calWant = "", calAsked = "";
  function calRequest(e) {
    var box = $("#rewards-calendar");
    return box && e.detail && e.detail.target === box ? box : null;
  }
  function calPressed(el) { return (el && el.dataset && (el.dataset.calStep || el.dataset.calView)) || null; }
  // A step pressed again while it loads (a held Enter, a double press) waits
  // for that answer: starting over at each press would never draw a page.
  // The side of the switch already on asks for nothing; it only takes back a
  // press on the other side that is still loading.
  document.addEventListener("htmx:confirm", function (e) {
    var box = calRequest(e), press = box && calPressed(e.detail.elt);
    if (!press) return;
    if (press === calStep) e.preventDefault();
    else if (press === calShown(box)) {
      e.preventDefault();
      if (calStep === "month" || calStep === "30") htmx.trigger(box, "htmx:abort");
    }
  });
  document.addEventListener("htmx:beforeRequest", function (e) {
    if (!calRequest(e)) return;
    calBusy = true;
    calStep = calPressed(e.detail.elt);
  });
  // The focus stays on the arrow pressed, or goes to the other one where that
  // one ends; "Latest" is gone once pressed and leaves it on ‹. On the switch
  // it stays on the side pressed, which is remembered once its page is here.
  // A reload keeps the day picked by hand.
  document.addEventListener("htmx:afterSwap", function (e) {
    if (e.target.id !== "rewards-calendar") return;
    var shown = calShown(e.target);
    rcPressed($$("[data-cal-view]", e.target), function (b) { return b.dataset.calView === shown; });
    if (!calStep) {
      var day = calPicked && $('.cal-t[data-date="' + calPicked + '"]', e.target);
      if (day) calPick(day);
      return;
    }
    calPicked = "";
    if (calStep === "month" || calStep === "30") {
      rcPick("pf-cal-view", calStep);
      var side = $('[data-cal-view="' + calStep + '"]', e.target);
      if (side) side.focus({ preventScroll: true });
      return;
    }
    var arrow = function (step) { return $('[data-cal-step="' + step + '"]:not([disabled])', e.target); };
    var b = calStep === "next" ? arrow("next") || arrow("prev") : arrow("prev") || arrow("next");
    if (b) b.focus({ preventScroll: true });
  });
  // afterRequest comes after the swap. A load that failed (no answer, or the
  // server's error state, data-cal-retry) is marked so the next KPI poll asks
  // again; a payout state is remembered only once its reload has succeeded.
  document.addEventListener("htmx:afterRequest", function (e) {
    var box = calRequest(e);
    if (!box) return;
    var ok = e.detail.successful && !$(".cal[data-cal-retry]", box);
    calBusy = false;
    calStep = null;
    if (ok) {
      if (calWant) calAsked = calWant;
      delete box.dataset.calFailed;
    } else {
      calAsked = "";
      if (!$(".cal", box)) box.dataset.calFailed = "";
      var mark = $("#rewards-kpis [data-rc-now]");
      if (mark) mark._calTried = true;
    }
    calWant = "";
  });
  // Each payout state is asked for once it has loaded, so a calendar that
  // can't agree never loops; a failed load is asked for again at most once a
  // KPI poll (each poll brings a new [data-rc-now], marked once tried or
  // failed), never on its own swap or another panel's, and only by a poll
  // whose payouts loaded (data-paid; "none" before the first): the retry
  // then reads the warm cache, never one more call to a failing Polymarket.
  // For the last 30 days a new UTC day is a new state too: they move on a day
  // without a payout, as the chart does; a month doesn't.
  function calSyncPaid(kpis) {
    var mark = $("[data-rc-now]", kpis), box = $("#rewards-calendar");
    if (!mark || !box || !window.htmx || calBusy || mark._calTried) return;
    var cal = $(".cal", box), paid = mark.dataset.paid;
    if (paid === undefined) return;
    var failed = cal ? cal.hasAttribute("data-cal-retry") : box.dataset.calFailed !== undefined;
    var want = paid, have = cal && cal.dataset.calPaid;
    if (cal && cal.dataset.calDay) { want += " " + mark.dataset.day; have += " " + cal.dataset.calDay; }
    var stale = !!cal && cal.hasAttribute("data-cal-latest") && want !== have && want !== calAsked;
    if (!failed && !stale) return;
    mark._calTried = true;
    calWant = stale ? want : "";
    htmx.ajax("GET", box.getAttribute("hx-get"), { source: box, target: box, swap: "innerHTML" }).catch(function () {});
  }

  function initBrowse() {
    var form = $("#browse-form");
    if (!form || !window.htmx) return;
    var results = $("#browse-results");
    // All browse requests sync on the results container. Listening in the capture phase on
    // the form runs before htmx's own handlers on the controls, in every engine. The search
    // trigger has no "changed" modifier, so the request aborted here is always replaced,
    // even when the text ends up as it was. Load more still carries the old query until the
    // new results replace it, so it is disabled in the meantime.
    function abort() {
      htmx.trigger(results, "htmx:abort");
      var more = $("#browse-more button");
      if (more) more.disabled = true;
    }
    form.addEventListener("input", function (e) { if (e.target.id === "browse-q") abort(); }, true);
    form.addEventListener("change", function (e) {
      if (e.target.id === "browse-sort" || e.target.id === "browse-dir") abort();
    }, true);
    // New results carry their own page URL (search, sort and filters). The address
    // bar follows it, so a reload or a shared link shows the same view. Replacing
    // the current entry adds no history step: Back leaves the page as before.
    // The Watchlist tab's rows have no filters to carry: its link is the tab
    // with the search and sort.
    results.addEventListener("htmx:afterSwap", function () {
      if (browseOnWatchlist()) { browseSetUrl(watchlistUrl()); return; }
      var state = $("#browse-state", results);
      var url = state && state.getAttribute("data-url");
      if (url) browseSetUrl(url);
    });
    // New rows show the watchlist as it was when they were asked for: any
    // star answer heard since is put back on them, once htmx has settled
    // their attributes.
    results.addEventListener("htmx:afterSettle", function (e) { watchSettle(e.target); });
    document.body.addEventListener("htmx:beforeSend", function (e) {
      if (results.contains(e.detail.target)) watchHeard = {};
    });
    // On the Watchlist tab the form's requests (a search, a sort, the switch
    // itself) ask for the watchlist's rows, with the search and sort only.
    form.addEventListener("htmx:configRequest", function (e) {
      var d = e.detail;
      if (d.elt !== form) return;
      if (browseOnWatchlist()) {
        d.path = "/markets/browse/watchlist";
        Object.keys(d.parameters).forEach(function (k) { if (k !== "q" && k !== "sort" && k !== "dir") delete d.parameters[k]; });
      } else if ((d.triggeringEvent && d.triggeringEvent.type === "pf:browse-tab") || !$("#browse-state", results)) {
        // All markets' rows must not be kept away by a filter typed out of
        // range and never applied, or the Watchlist's rows would stay under
        // All markets: the switch back asks for them without that value, and
        // so does a search or a sort that replaces that request before its
        // rows are shown. The value stays in its field; once All markets'
        // rows are shown, a search, a sort and Apply stop on it as before.
        d.errors.forEach(function (err) { if (err.elt.name) delete d.parameters[err.elt.name]; });
        d.errors.length = 0;
      }
    });
    // A reload can bring back the fields' old on/off state: the tab decides.
    var fields = $("#browse-filter-fields");
    if (fields) fields.disabled = browseOnWatchlist();
    // The Watchlist tab's rows come with the list's size: another browser tab
    // may have changed it.
    document.body.addEventListener("pf-watch-count", function (e) { watchCount((e.detail || {}).count); });
  }

  // ── find markets on a phone (below 1024 px) ─────────────────────────────
  // There the filters are a bottom sheet over a dimmed page (phone.css).
  // A tap on the dimmed page closes it without this (it lands on the Filters
  // button, whose pseudo-element the dimming is); its Close button and Esc
  // do the same here and hand focus back to the Filters button, and Tab stays
  // inside it. Open, the sheet is a modal dialog with focus on its Close
  // button, so a screen reader starts in it and leaves the page behind it
  // alone. It is one only while it is a sheet: at desktop width the panel
  // stays the plain popover of the markup, with focus left on the Filters
  // button. The listeners live as long as the page: its filters do too.
  function initBrowsePhone() {
    var filters = $("#browse-filters"), close = $("#browse-filters-close");
    if (!filters || !close) return;
    var panel = $(".browse-filter-panel", filters);
    var SHEET = { role: "dialog", "aria-modal": "true", "aria-label": "Filters" };
    function asSheet() {
      var sheet = PHONE.matches && filters.open;
      Object.keys(SHEET).forEach(function (name) {
        if (sheet) panel.setAttribute(name, SHEET[name]); else panel.removeAttribute(name);
      });
      return sheet;
    }
    function shut() { filters.open = false; $("summary", filters).focus(); }
    close.addEventListener("click", shut);
    filters.addEventListener("toggle", function () { if (asSheet()) close.focus(); else sheetGone("press"); });
    PHONE.addEventListener("change", asSheet);
    document.addEventListener("keydown", function (e) {
      if (!PHONE.matches || !filters.open) return;
      if (e.key === "Escape") shut();
      else if (e.key === "Tab") trapTab(e, panel);
    });
  }

  // A page with watchlist stars (Find Markets, a market's own page) has
  // #watch-live.
  function initWatch() {
    if (!$("#watch-live") || !window.htmx) return;
    document.body.addEventListener("htmx:configRequest", function (e) {
      if (isWatchPath(e.detail.path)) e.detail.timeout = WATCH_TIMEOUT_MS;
    });
    document.body.addEventListener("pf-watch", function (e) { watchSaid(e.detail || {}); });
    // An answer says what happened itself (pf-watch, or pf-error's toast), and
    // a session that ended sends the page to the login. Anything else (no
    // connection, a timeout, an error page) is said here. The star is left as
    // it was, though a request that timed out may still have been saved: the
    // next click or a reload shows where the market stands.
    document.body.addEventListener("htmx:afterRequest", function (e) {
      var d = e.detail, xhr = d.xhr;
      if (!d.pathInfo || !isWatchPath(d.pathInfo.requestPath)) return;
      if (xhr && (xhr.getResponseHeader("HX-Trigger") || xhr.getResponseHeader("HX-Redirect"))) return;
      var said = "Polyfarmer didn't answer, so the star may not have been saved. Reload the page to check.";
      toast("Couldn't update the watchlist", said, "err", -1, null, said);
    });
  }

  // ── find markets: All markets | Watchlist, and each row's star ──────────
  // The hidden #browse-tab field is the tab: it is enabled, and so sent (which
  // keeps ?tab=watchlist in the page link), only on the Watchlist tab.
  function browseOnWatchlist() { var tab = $("#browse-tab"); return !!tab && !tab.disabled; }
  function watchlistUrl() {
    var q = $("#browse-q").value.trim();
    return "/markets/browse?tab=watchlist" + (q ? "&q=" + encodeURIComponent(q) : "") +
      "&sort=" + encodeURIComponent($("#browse-sort").value) + "&dir=" + encodeURIComponent($("#browse-dir").value);
  }
  function browseSetUrl(url) {
    if (url !== location.pathname + location.search) history.replaceState(history.state, "", url);
  }
  function browseSetTab(el) {
    var tab = $("#browse-tab"), form = $("#browse-form"), watchlist = el.dataset.tab === "watchlist";
    if (!tab || !form || !window.htmx || watchlist === !tab.disabled) return;
    tab.disabled = !watchlist;
    $$("button", el.parentElement).forEach(function (b) {
      b.classList.toggle("selected", b === el);
      b.setAttribute("aria-pressed", String(b === el));
    });
    // Filters never apply to the watchlist: one must not hide a watched
    // market. Their fields are switched off there, so htmx neither checks
    // nor sends a value typed in them; it is kept for All markets.
    var filters = $("#browse-filters"), fields = $("#browse-filter-fields");
    filters.open = false; filters.hidden = watchlist;
    if (fields) fields.disabled = watchlist;
    // The link follows the switch at once; All markets' rows then bring
    // their own (with the filters).
    var url = new URL(location.href);
    url.searchParams.delete("tab");
    browseSetUrl(watchlist ? watchlistUrl() : url.pathname + url.search);
    htmx.trigger(form, "pf:browse-tab");
  }

  // ── watchlist stars: on Find Markets' rows and on a market's own page ───
  // A star posts its market (its own slug, and the condition id its row
  // carries or, on a market's own page, the star itself) to
  // /markets/watch or /markets/unwatch. The answer is an event: pf-watch with
  // where the market stands and the list's size, or pf-error (a toast) with
  // the star left as it is. One request per market at a time: a double click
  // is one. htmx gives an element one request at a time and drops what queues
  // behind it, so each request has a sender of its own, outside the rows: no
  // star waits for another market's answer or is lost behind it, and an
  // answer that lands after the rows were replaced is still heard.
  var WATCH_TIMEOUT_MS = 15000;
  var watchBusy = {};
  // Star answers heard since rows were last asked for: condition id → on the
  // list or not. Rows already on their way then may be older than these.
  var watchHeard = {};
  function isWatchPath(path) { return path === "/markets/watch" || path === "/markets/unwatch"; }
  function watchToggle(star) {
    var named = star.closest("[data-condition-id]"), id = named && named.dataset.conditionId, live = $("#watch-live");
    var csrf = $('form[action="/logout"] input[name="csrf"]');
    if (!id || !live || !csrf || !window.htmx || watchBusy[id]) return;
    var from = document.createElement("span");
    from.hidden = true;
    live.after(from);
    watchBusy[id] = true;
    function done() { delete watchBusy[id]; from.remove(); }
    var path = star.getAttribute("aria-pressed") === "true" ? "/markets/unwatch" : "/markets/watch";
    htmx.ajax("POST", path, {
      source: from, target: from, swap: "none",
      values: { csrf: csrf.value, condition_id: id, slug: star.dataset.slug }
    }).then(done, done);
  }
  // A market can be listed twice (the listing shifts between Load more
  // pages), so it is found by its rows, not by one star's id.
  function watchRows(id) {
    return $$("#browse-results tr[data-condition-id]").filter(function (row) { return row.dataset.conditionId === id; });
  }
  // Every star of a market on the page: its rows' on Find Markets, and one
  // that names the market itself (a market's own page).
  function watchStars(id) {
    var own = $$(".star[data-condition-id]").filter(function (star) { return star.dataset.conditionId === id; });
    return watchRows(id).map(function (row) { return $(".star", row); }).filter(Boolean).concat(own);
  }
  function watchShow(id, watched) {
    watchRows(id).forEach(function (row) { row.toggleAttribute("data-watched", watched); });
    watchStars(id).forEach(function (star) {
      star.setAttribute("aria-pressed", String(watched));
      star.setAttribute("data-tip", watched ? "Remove from watchlist" : "Add to watchlist");
      tipRefresh(star);
    });
  }
  function watchCount(n) {
    var count = $("#watch-count");
    if (count && Number.isInteger(n) && n >= 0) count.textContent = n;
  }
  function watchSaid(d) {
    var id = String(d.condition_id || ""), watched = !!d.watched, live = $("#watch-live");
    watchCount(d.count);
    watchHeard[id] = watched;
    var star = watchStars(id)[0];
    watchShow(id, watched);
    if (live && star) live.textContent = (watched ? "Added to watchlist: " : "Removed from watchlist: ") + (star.getAttribute("aria-label") || "").replace(/^Watchlist: /, "");
    if (watchlistFollow(id, watched)) watchlistAsk();
  }
  // After a swap in the results (`swapped`: what htmx settled). A second copy
  // of a market gives up its id, so no id is on the page twice (htmx puts
  // focus back by id). Then what was heard while these rows were on their
  // way is shown on them and, on the Watchlist tab, followed by its table.
  function watchSettle(swapped) {
    $$(".star[id]", swapped).forEach(function (star) {
      if (document.getElementById(star.id) !== star) star.removeAttribute("id");
    });
    var heard = watchHeard, ask = false;
    Object.keys(heard).forEach(function (id) {
      watchShow(id, heard[id]);
      if (watchlistFollow(id, heard[id])) ask = true;
    });
    if (ask) watchlistAsk();
  }
  // The Watchlist tab's table is the watchlist. When it and an answer
  // disagree (a market taken off still has its row; one added has none, as
  // when its save was answered after the tab's rows), the row goes and this
  // says to ask for the rows again: for the new market's row, the tally
  // under them or, after the last one, the empty list's hint. Asking again
  // starts what was heard afresh, so one answer asks at most once.
  function watchlistFollow(id, watched) {
    // All markets' rows are still shown until the tab's own arrive.
    if (!browseOnWatchlist() || $("#browse-results #browse-state")) return false;
    var rows = watchRows(id);
    if (watched === rows.length > 0) return false;
    if (!watched) watchlistDrop(rows);
    return true;
  }
  function watchlistAsk() { htmx.trigger($("#browse-form"), "pf:browse-tab"); }
  // Focus goes from a row that leaves to the next star (else the one before,
  // else the Watchlist tab); htmx puts it back on the same star, by its id,
  // when the rows come again.
  function watchlistDrop(rows) {
    var stars = $$("#browse-results .star"), at = stars.indexOf($(".star", rows[0]));
    function stays(star) { return rows.indexOf(star.closest("tr")) < 0; }
    var next = stars.slice(at + 1).filter(stays)[0] || stars.slice(0, Math.max(at, 0)).filter(stays).pop() ||
      $('.browse-tabs [data-tab="watchlist"]');
    var focused = document.activeElement;
    var move = !focused || focused === document.body || rows.some(function (row) { return row.contains(focused); });
    rows.forEach(function (row) {
      var star = $(".star", row);
      row.remove();
      if (star) tipRefresh(star);
    });
    if (move && next) next.focus();
  }

  // ── rewards share card ──────────────────────────────────────────────────
  // One dialog for every Share button (found by the click router, as htmx may
  // re-render them). The server draws each style as a self-contained SVG;
  // Copy image draws the preview, as loaded, at 2x on a canvas and copies it
  // as a PNG, so what is copied is what is shown. The styles are the
  // buttons under the preview. It opens on the one shown last, whose file name
  // is kept in "pf-share".
  // A card is kept as its loaded <img> for a minute, as long as the server
  // keeps today's rewards, so a switch or another opening shows it at once.
  // Cards are only kept as a set, all asked for with one stamp. Opening or
  // choosing after its minute starts a new set; nothing else does, so the card
  // on show never changes by itself.
  var SHARE_KEEP_MS = 60000, DAY_MS = 86400000;
  var SHARE_FAILED = "Couldn't copy here. Right-click the preview to copy or save it.";
  // loaded: the current preview is in. copying: a copy is in flight. gen:
  // bumped for every preview shown and on close, so a late load, error or
  // copy result from an earlier one is ignored. saved: "pf-share" as last read.
  // openedAt: when the dialog last opened. stamp: when the set was first asked
  // for. asked: how many cards were asked for. cards: the set, by file name:
  // { img, loaded, ready, png }. ahead: the card being loaded before anyone
  // asks for it. blank: the <img> without a card.
  var share = {
    at: 0, saved: "", stamp: 0, openedAt: 0, gen: 0, noteTimer: 0, opener: null, loaded: false, copying: false,
    asked: 0, cards: {}, keepTimer: 0, ahead: null, blank: null
  };
  function sharePicks() { return $$("#pf-share [data-share-style]"); }
  function shareFile(pick) { return pick.getAttribute("data-share-style"); }
  function shareNote(text, tone) {
    var note = $("#pf-share-note");
    clearTimeout(share.noteTimer);
    note.textContent = text; note.className = "share-note" + (tone ? " " + tone : "");
    if (tone === "ok") share.noteTimer = setTimeout(function () { shareNote(""); }, 2000);
  }
  // aria-disabled, not disabled: a disabled button drops focus to <body>,
  // where the dialog's arrow keys no longer reach. shareCopy checks the state.
  function shareSyncCopy() { $("#pf-share-copy").setAttribute("aria-disabled", String(!share.loaded || share.copying)); }
  // The card of a style: the one kept, or one now on its way.
  function shareCard(pick) {
    var file = shareFile(pick); if (share.cards[file]) return share.cards[file];
    var img = share.blank.cloneNode(false), card = share.cards[file] = { img: img, loaded: false, png: null };
    img.alt = "Rewards card, " + pick.getAttribute("aria-label");
    card.ready = new Promise(function (resolve, reject) {
      img.onload = function () { card.loaded = true; resolve(); };
      img.onerror = function () { if (share.cards[file] === card) delete share.cards[file]; reject(new Error("no card")); };
    });
    // n: asked again at the same address, a browser waits on the request just dropped.
    img.src = "/rewards/share/" + file + ".svg?t=" + share.stamp + "&n=" + (++share.asked);
    return card;
  }
  function shareShow() {
    var gen = ++share.gen, picks = sharePicks(), pick = picks[share.at];
    share.loaded = false; shareSyncCopy();
    picks.forEach(function (p) { p.setAttribute("aria-current", String(p === pick)); });
    shareNote("");
    // Until it is in, the card before it stays, and Copy waits.
    var card = shareCard(pick);
    card.ready.then(function () {
      if (gen !== share.gen) return;
      $("#pf-share-img").replaceWith(card.img);
      share.loaded = true; shareSyncCopy();
      shareLoadAhead();
    }, function () {
      if (gen === share.gen) shareNote("Couldn't load the card. Try again in a moment.", "err");
    });
  }
  // The styles not asked for yet, one at a time, while the one chosen is in.
  // After a failure the next card shown takes it up again.
  function shareLoadAhead() {
    if (share.ahead || !share.loaded || !$("#pf-share").open) return;
    if (navigator.connection && navigator.connection.saveData) return;
    var next = sharePicks().find(function (p) { return !share.cards[shareFile(p)]; }); if (!next) return;
    var card = share.ahead = shareCard(next);
    card.ready.then(
      function () { if (share.ahead === card) { share.ahead = null; shareLoadAhead(); } },
      function () { if (share.ahead === card) share.ahead = null; });
  }
  function shareKept() {
    var now = Date.now(), age = now - share.stamp;
    return age >= 0 && age < SHARE_KEEP_MS && Math.floor(now / DAY_MS) === Math.floor(share.stamp / DAY_MS);
  }
  // Lets go of a card; one still on its way is stopped. The one on show stays
  // whole until another takes its place.
  function shareDropCard(file) {
    var card = share.cards[file]; if (!card) return;
    if (share.ahead === card) share.ahead = null;
    if (!card.img.isConnected) card.img.removeAttribute("src");
    delete share.cards[file];
  }
  // Stops the cards still on their way and lets go of every PNG; with `all`,
  // of the loaded cards too.
  function shareDrop(all) {
    Object.keys(share.cards).forEach(function (file) {
      var card = share.cards[file];
      card.png = null;
      if (all || !card.loaded) shareDropCard(file);
    });
  }
  // A new set, if the one kept has run out. Says whether it had.
  function shareRenew() {
    if (shareKept()) return false;
    shareDrop(true);
    share.stamp = Date.now();
    return true;
  }
  // On a phone the row scrolls sideways. "nearest" moves it only as far as the
  // picture was cut off, so the second tap of a double tap is still on it.
  function shareReveal(inline) { sharePicks()[share.at].scrollIntoView({ block: "nearest", inline: inline }); }
  function sharePick(at) {
    var picks = sharePicks(), inRow = picks.indexOf(document.activeElement) >= 0;
    shareRenew();
    // Chosen again while its card isn't in: the request may hang, so ask anew.
    if (at === share.at && !share.loaded) shareDropCard(shareFile(picks[at]));
    share.at = at;
    setPref("pf-share", shareFile(picks[at]));
    share.saved = pref("pf-share", "");
    shareShow();
    if (inRow) picks[at].focus({ preventScroll: true });
    shareReveal("nearest");
  }
  function shareStep(by) { var count = sharePicks().length; sharePick((share.at + by + count) % count); }
  // Another tab may have chosen since. A value that hasn't changed says nothing
  // new: where storage can't be read or written, the choice made here holds.
  function shareRecall() {
    var saved = pref("pf-share", ""); if (saved === share.saved) return;
    share.saved = saved;
    share.at = Math.max(0, sharePicks().map(shareFile).indexOf(saved));   // a style that is gone: the first
  }
  function shareOpen(opener) {
    var d = $("#pf-share"); if (!d || d.open) return;
    clearTimeout(share.keepTimer);
    shareRecall();
    // The last card is still there when this comes before its close event.
    if (shareRenew()) $("#pf-share-img").replaceWith(share.blank);
    share.opener = opener;
    shareShow();
    d.showModal();
    shareReveal("start");   // on whole steps, where the row's end is cut as phone.css plans it
    $("#pf-share-copy").focus();
    share.openedAt = performance.now();
  }
  // The loaded preview as a 2400x1350 PNG. Same origin, so the canvas isn't
  // tainted. Every failure rejects, so the caller always hears back.
  function shareImage(img) {
    return new Promise(function (resolve, reject) {
      try {
        var c = document.createElement("canvas");
        c.width = 2400; c.height = 1350;
        var ctx = c.getContext("2d");
        if (!ctx) throw new Error("no canvas");
        ctx.drawImage(img, 0, 0, c.width, c.height);
        c.toBlob(function (b) {
          c.width = c.height = 0;   // its 13 MB, without waiting for the garbage collector
          if (b) resolve(b); else reject(new Error("no image"));
        }, "image/png");
      } catch (err) { reject(err); }
    });
  }
  // The shown card's PNG, made once per opening. Drawing it freezes the page
  // for up to a second or so, so it starts when the pointer reaches Copy and
  // not at every switch.
  function sharePng() {
    var card = share.cards[shareFile(sharePicks()[share.at])];
    if (!card.png) {
      var png = card.png = shareImage(card.img);
      png.catch(function () { if (card.png === png) card.png = null; });   // the next try starts over
    }
    return card.png;
  }
  // Not over plain http, which has no navigator.clipboard.
  function shareCanCopy() { return !!(navigator.clipboard && navigator.clipboard.write) && typeof ClipboardItem !== "undefined"; }
  function sharePrepareCopy() { if (share.loaded && shareCanCopy()) sharePng(); }
  function shareCopy() {
    if (!share.loaded || share.copying) return;
    if (!shareCanCopy()) { shareNote(SHARE_FAILED, "err"); return; }
    var btn = $("#pf-share-copy"), dlg = $("#pf-share"), gen = share.gen;
    share.copying = true; shareSyncCopy();
    // Report only on the card still shown; otherwise just re-enable.
    var done = function (text, tone) {
      share.copying = false; shareSyncCopy();
      if (!dlg.open || share.gen !== gen) return;
      shareNote(text, tone);
      if (!dlg.contains(document.activeElement) || document.activeElement === dlg) btn.focus();
    };
    try {
      // The PNG goes in as a promise, inside the click: Safari refuses a
      // clipboard write that starts after the click has been handled.
      navigator.clipboard.write([new ClipboardItem({ "image/png": sharePng() })]).then(
        function () { done("Copied", "ok"); },
        function () { done(SHARE_FAILED, "err"); });
    } catch (err) { done(SHARE_FAILED, "err"); }
  }
  function initShare() {
    var d = $("#pf-share"); if (!d) return;
    share.blank = $("#pf-share-img");
    // On a phone the sheet comes up under the finger: the rest of a double tap
    // on Share must not choose a style (it would be remembered) or close it.
    function dropDoubleTapRest(e) { if (tapTooSoon(e, share.openedAt)) dropTap(e); }
    d.addEventListener("mousedown", dropDoubleTapRest, true);
    d.addEventListener("click", dropDoubleTapRest, true);
    $("#pf-share-copy").addEventListener("click", shareCopy);
    $("#pf-share-copy").addEventListener("pointerenter", sharePrepareCopy);
    $("#pf-share-copy").addEventListener("pointerdown", sharePrepareCopy);
    d.addEventListener("click", function (e) {
      if (e.target === d) { d.close(); return; }   // the backdrop
      var t = e.target.closest("[data-share-style], [data-share-close]"); if (!t) return;
      if (t.hasAttribute("data-share-close")) d.close();
      else sharePick(sharePicks().indexOf(t));
    });
    d.addEventListener("keydown", function (e) {
      if (e.key === "ArrowLeft" || e.key === "ArrowRight") { e.preventDefault(); shareStep(e.key === "ArrowLeft" ? -1 : 1); }
    });
    d.addEventListener("close", function () {
      if (d.open) return;   // the event comes after close(): opened again since
      sheetGone("press");
      clearTimeout(share.noteTimer); clearTimeout(share.keepTimer);
      share.gen++; share.loaded = false; shareSyncCopy();
      $("#pf-share-img").replaceWith(share.blank);
      shareDrop(false);
      // At most the minute, also when the clock was set back since.
      share.keepTimer = setTimeout(function () { shareDrop(true); }, Math.min(SHARE_KEEP_MS, share.stamp + SHARE_KEEP_MS - Date.now()));
      // Back to the Share button that opened it, if a refresh hasn't replaced it.
      if (share.opener && share.opener.isConnected) share.opener.focus();
      share.opener = null;
    });
  }

  // ── positions: an event's collapsed lost rows ───────────────────────────
  // #pos-body re-renders every 15 s with the rows hidden again: remember which
  // events are open and re-open them after each swap.
  var lostOpen = new Set();
  function setLostOpen(btn, open) {
    var ids = btn.getAttribute("aria-controls").split(" ");
    ids.forEach(function (id) { var r = document.getElementById(id); if (r) r.hidden = !open; });
    btn.setAttribute("aria-expanded", String(open));
    btn.textContent = (open ? "Hide " : "Show ") + ids.length + (open ? " ▴" : " ▾");
  }
  document.addEventListener("htmx:afterSwap", function (e) {
    if (e.target.id !== "pos-body" || !lostOpen.size) return;
    $$('[data-action="lost-expand"]', e.target).forEach(function (b) { if (lostOpen.has(b.dataset.event)) setLostOpen(b, true); });
  });

  // ── click router (data-action) ──────────────────────────────────────────
  document.addEventListener("click", function (e) {
    var el = e.target.closest("[data-action]"); if (!el) return;
    var a = el.dataset.action;
    switch (a) {
      case "theme": setTheme(theme() === "dark" ? "light" : "dark"); break;
      case "pref-theme": setTheme(el.dataset.value); break;
      case "pref-toasts": setPref("pf-toasts", el.dataset.value); syncPrefSegs(); break;
      case "strip-reset": saveStrip({ on: [], off: [] }); break;
      case "strip-more": if (stripMoreOpen) closeStripMore(false); else openStripMore(); break;
      case "drawer-close": drawerClose(); break;
      case "share": shareOpen(el); break;
      case "reveal": {
        var k = $("#private_key"), show = k.type === "password";
        k.type = show ? "text" : "password"; el.setAttribute("aria-pressed", show); el.setAttribute("aria-label", show ? "Hide private key" : "Show private key");
        break;
      }
      case "pick-wallet": $("#proxy_wallet").value = el.dataset.addr; break;
      case "filter": {
        var kind = el.dataset.kind, v = el.dataset.value;
        if (kind === "att") actAtt = v; else actCat = v;
        $$('[data-action="filter"][data-kind="' + kind + '"]').forEach(function (c) { c.classList.toggle("selected", c === el); });
        applyActivityFilter(); break;
      }
      case "picker-toggle": setPickerDim(!!el.dataset.shown); break;
      case "lost-expand": {
        var open = el.getAttribute("aria-expanded") !== "true";
        if (open) lostOpen.add(el.dataset.event); else lostOpen.delete(el.dataset.event);
        setLostOpen(el, open);
        break;
      }
      case "browse-tab": browseSetTab(el); break;
      case "watch-star": watchToggle(el); break;
      case "position-tab": {
        var tab = $("#pos-tab");
        if (tab.value === el.dataset.tab || !window.htmx) break;
        tab.value = el.dataset.tab;
        $$("button", el.parentElement).forEach(function (b) {
          b.classList.toggle("selected", b === el);
          b.setAttribute("aria-pressed", String(b === el));
        });
        var body = $("#pos-body");
        htmx.trigger(body, "htmx:abort");
        htmx.trigger(body, "pf:position-tab");
        break;
      }
      case "side": if (MV) mvSelectSide(parseInt(el.dataset.side, 10)); break;
      case "mode": if (MV) mvSetMode(el.dataset.mode); break;
      // Right after a Yes/No switch the other outcome's ladder is still on
      // screen until the new one arrives: its prices aren't this outcome's.
      case "book-price": if (MV && MV.shown && MV.shown.side === MV.side) { $("#price").value = fmtC(num(el.dataset.price) * 100); mvSyncShares(); mvUpdate(); } break;
      case "group": if (MV) mvSetGroup(el.dataset.group); break;
      case "collapse": setCollapsed(el.dataset.key, el.getAttribute("aria-expanded") === "true"); break;
      case "rc-range": case "rc-mode": case "rc-style": {
        var rc = el.closest(".rc"), what = el.dataset.action.slice(3);
        if (rc) { rcPick("pf-rc-" + what + "-" + rc.dataset.rc, el.dataset[what]); rcApply(rc); }
        break;
      }
      case "cal-day": calPick(el); break;
      case "rc-prior": {
        var rcv = el.closest("[data-rc-view]");
        if (rcv) { rcPick("pf-rc-back-" + rcv.dataset.rcView, el.dataset.n); rcSyncPrior(rcv); $$(".rc-plot", rcv).forEach(rcHide); }
        break;
      }
      case "range": if (MV) { MV.range = el.dataset.range; $$("#ranges button").forEach(function (b) { b.classList.toggle("selected", b === el); }); mvLoadChart(); } break;
    }
  });

  // Market thumbnails come from Polymarket's CDN; hide any that fail to load.
  document.addEventListener("error", function (e) { if (e.target.tagName === "IMG") e.target.style.visibility = "hidden"; }, true);
  document.addEventListener("input", function (e) { if (e.target.matches && e.target.matches("[data-keycheck]")) onKeyInput(e.target); });
  document.addEventListener("scroll", function (e) { if (MV && e.target && e.target.id === "book") MV.scrolled = true; }, true);

  // ── tooltips: one floating bubble on <body>, never clipped by a container ──
  // Any element with data-tip has one: the "i" marks (.tip) and a watchlist star.
  // tipRefresh(el): el's text changed or el left the page while its bubble
  // may be showing (a star just clicked): show the new text, or put it away.
  var tipRefresh = function () {};
  function initTips() {
    var tip = document.createElement("div");
    tip.id = "pf-tip"; tip.setAttribute("role", "tooltip");
    // Empty until shown: kept out of the accessibility tree meanwhile.
    tip.setAttribute("aria-hidden", "true");
    document.body.appendChild(tip);
    var owner = null;
    function unlink() {
      if (owner && owner.getAttribute("aria-describedby") === tip.id) owner.removeAttribute("aria-describedby");
      owner = null;
    }
    function show(el) {
      var text = el.getAttribute("data-tip"); if (!text) return;
      tip.textContent = text;
      tip.removeAttribute("aria-hidden");
      if (owner !== el) {
        unlink();
        owner = el;
        // Keep any description provided by the markup.
        if (!owner.hasAttribute("aria-describedby")) owner.setAttribute("aria-describedby", tip.id);
      }
      positionTip();
      tip.classList.add("show");
    }
    function positionTip() {
      tip.style.left = "0px"; tip.style.top = "0px";
      var r = owner.getBoundingClientRect(), w = tip.offsetWidth, h = tip.offsetHeight;
      var left = Math.min(Math.max(8, r.left + r.width / 2 - w / 2), innerWidth - w - 8);
      var top = r.top - h - 8;
      if (top < 8) top = r.bottom + 8;            // no room above → open below
      tip.style.left = left + "px"; tip.style.top = top + "px";
    }
    function hide() {
      tip.classList.remove("show"); tip.setAttribute("aria-hidden", "true");
      unlink();
    }
    tipRefresh = function (el) { if (owner !== el) return; if (el.isConnected) show(el); else hide(); };
    document.addEventListener("mouseover", function (e) { var el = e.target.closest && e.target.closest("[data-tip]"); if (el) show(el); });
    function leave(e) { if (owner && owner.contains(e.target) && !owner.contains(e.relatedTarget)) hide(); }
    document.addEventListener("mouseout", leave);
    document.addEventListener("focusin", function (e) { var el = e.target.closest && e.target.closest("[data-tip]"); if (el) show(el); });
    document.addEventListener("focusout", leave);
    document.addEventListener("scroll", function (e) { if (owner && e.target.contains(owner)) hide(); }, true);
    function beforeSwap(e) {
      var d = e.detail;
      // Neither redraws the head row, where the bubbles are; htmx:afterSwap checks the owner.
      if (d.swapOverride === "none" || d.swapOverride === CHANGED_FARMS) return;
      if (owner && d.shouldSwap && d.target.contains(owner)) hide();
    }
    document.addEventListener("htmx:beforeSwap", beforeSwap);
    document.addEventListener("htmx:oobBeforeSwap", beforeSwap);
    document.addEventListener("htmx:afterSwap", function () {
      if (!owner) return;
      if (owner.isConnected) positionTip(); else hide();
    });
  }

  // ── folded sidebar: each entry's name in a bubble beside its icon ───────
  // Folded, the labels are font-size 0 (still the accessible names), so the
  // bubble only repeats them visually and stays aria-hidden.
  var sideTip = null, sideTipOwner = null;
  function sideEntry(t) { return t && t.closest ? t.closest(".sidebar .brand, .sidebar .nav a, .sidebar .nav-btn") : null; }
  function showSideTip(el) {
    if (!isCollapsed("sidebar")) return;
    if (!sideTip) {
      sideTip = document.createElement("div");
      sideTip.id = "pf-side-tip"; sideTip.setAttribute("aria-hidden", "true");
      document.body.appendChild(sideTip);
    }
    sideTipOwner = el;
    sideTip.textContent = el.innerText.trim();
    var r = el.getBoundingClientRect();
    sideTip.style.left = r.right + 10 + "px";
    sideTip.style.top = r.top + r.height / 2 - sideTip.offsetHeight / 2 + "px";
    sideTip.classList.add("show");
  }
  function hideSideTip() { if (sideTip) sideTip.classList.remove("show"); sideTipOwner = null; }
  // After a fold or unfold under the pointer or keyboard focus, the toggle's
  // bubble follows its new name (or goes away once the labels are back).
  function syncSideTip() {
    hideSideTip();
    var t = $("#pf-side-toggle");
    if (t && t.matches(":hover, :focus-visible")) showSideTip(t);
  }
  document.addEventListener("mouseover", function (e) { var el = sideEntry(e.target); if (el && el !== sideTipOwner) showSideTip(el); });
  document.addEventListener("focusin", function (e) { var el = sideEntry(e.target); if (el) showSideTip(el); });
  function leaveSide(e) { if (sideTipOwner && sideTipOwner.contains(e.target) && !sideTipOwner.contains(e.relatedTarget)) hideSideTip(); }
  document.addEventListener("mouseout", leaveSide);
  document.addEventListener("focusout", leaveSide);

  // ── "Expires → Custom…" ──────────────────────────────────────────────────
  // The custom hours/days inputs are only enabled (and so only validated and
  // sent) while Custom is chosen; a stale value can't block a preset submit.
  function syncExpiry(root) {
    $$(".exp-field", root).forEach(function (f) {
      var sel = $('select[name="expires_in"]', f); if (!sel) return;
      var on = sel.value === "custom";
      f.classList.toggle("is-custom", on);
      $$(".exp-custom .input", f).forEach(function (i) { i.disabled = !on; });
      var n = $(".exp-custom input", f); if (n) n.required = on;
    });
  }
  document.addEventListener("change", function (e) {
    var sel = e.target;
    if (!(sel.matches && sel.matches('.exp-field select[name="expires_in"]'))) return;
    var f = sel.closest(".exp-field");
    syncExpiry(f.parentNode);
    if (sel.value === "custom") { var n = $(".exp-custom input", f); if (n) n.focus(); }
  });

  function initAlertsSummary() {
    var alertBox = 'input[type="checkbox"][data-alert-label]';
    document.addEventListener("change", function (e) {
      if (!e.target.matches(alertBox)) return;
      var summary = $("#alerts-summary");
      if (!summary) return;
      var labels = [];
      document.querySelectorAll(alertBox + ":checked").forEach(function (box) { labels.push(box.dataset.alertLabel); });
      summary.textContent = "Discord alerts · " + (labels.join(", ") || "off");
    });
  }

  // ── Settings > Notifications: tick a whole column, row or table ─────────
  // The bulk boxes have no name, so only the per-market boxes are saved.
  // Each shows ticked when all its boxes are, and half-ticked when some are.
  function bulkTargets(table, bulk) {
    var kind = bulk.dataset.bulk;
    if (kind === "row") return bulk.closest("tr").querySelectorAll("input[data-col]");
    if (kind === "all") return table.querySelectorAll("tbody input[data-col]");
    return table.querySelectorAll('tbody input[data-col="' + kind + '"]');
  }
  function syncBulk(table) {
    table.querySelectorAll("input[data-bulk]").forEach(function (bulk) {
      var boxes = Array.prototype.slice.call(bulkTargets(table, bulk));
      var on = boxes.filter(function (b) { return b.checked; }).length;
      bulk.checked = boxes.length > 0 && on === boxes.length;
      bulk.indeterminate = on > 0 && on < boxes.length;
    });
  }
  function initNotifyBulk() {
    document.addEventListener("change", function (e) {
      var table = e.target.closest && e.target.closest("#notify-markets");
      if (!table) return;
      if (e.target.matches("input[data-bulk]")) {
        var on = e.target.checked;
        bulkTargets(table, e.target).forEach(function (b) { b.checked = on; });
      }
      syncBulk(table);
    });
    var sync = function (root) { var t = root.querySelector && root.querySelector("#notify-markets"); if (t) syncBulk(t); };
    sync(document);
    document.body.addEventListener("htmx:afterSwap", function () { sync(document); });
  }

  // ── Settings on a phone (below 1024 px) ─────────────────────────────────
  // Two taps put another part of the page under the finger: a jump to a panel,
  // and a button whose answer replaces its panel or adds a line above it
  // (saving a webhook brings Remove, which asks nothing first).
  function initSettingsPhone() {
    var root = $(".settings"); if (!root) return;
    var movedAt = -SETTLE_MS, told = {};   // the toast for each panel's last answer
    function moved() { movedAt = performance.now(); }
    root.addEventListener("click", function (e) {
      // Hiding a key that is shown always works.
      if (tapTooSoon(e, movedAt) && !e.target.closest('[data-action="reveal"][aria-pressed="true"]')) dropTap(e);
    }, true);
    root.parentElement.addEventListener("click", function (e) { if (e.target.closest('a[href*="#"]')) moved(); });
    root.addEventListener("htmx:afterSwap", function (e) {
      moved();
      // A panel says at its top what a save did, and on a phone the button that
      // sent it can be screens below: then a toast says it too. The answer is the
      // last one (a warning that stands comes first); the wallet look-up's notes
      // have no role and need no toast.
      var said = PHONE.matches && $$(e.target.id === "save-region" ? ".alert" : ".alert[role]", e.target).pop(); if (!said) return;
      var at = said.getBoundingClientRect(), failed = said.classList.contains("err");
      var top = $("#status-strip").getBoundingClientRect().bottom, end = $("#pf-sidebar").getBoundingClientRect().top;
      if (told[e.target.id]) told[e.target.id].remove();
      told[e.target.id] = at.top < top || at.bottom > end ? toast(said.textContent.trim(), "", failed ? "err" : "pos", failed ? -1 : 6000) : null;
    });
    // The info dot by Private key is inside its label: a tap would go on to the
    // field, which opens the keyboard and puts the warning away.
    root.addEventListener("click", function (e) { if (PHONE.matches && e.target.closest("label .tip")) e.preventDefault(); });
  }

  // ── top-strip market box ────────────────────────────────────────────────
  // The server decides what the text opens (/markets/resolve); this only
  // previews it, with no request per keystroke. Mirrors read_pasted in
  // src/web/markets.rs closely enough for a hint.
  var SLUG_RE = /^[A-Za-z0-9_-]{1,200}$/;
  var SECRET_NOTE = "That looks like a key or secret, so it wasn’t pasted.";
  // A wallet key, as looks_secret on the server sees it (also with control
  // characters removed, so a tab- or newline-split key counts): never shown,
  // pasted or sent.
  function looksSecret(t) {
    var isKey = function (s) { return /[0-9a-fA-F]{64}/.test(s) || s.indexOf("PRIVATE KEY") >= 0; };
    return isKey(t) || isKey(t.replace(/[\u0000-\u001f\u007f-\u009f]/g, ""));
  }
  function isHyphenSlug(t) { return SLUG_RE.test(t) && t.indexOf("-") >= 0; }
  // An http(s) URL, or a scheme-less polymarket.com one; else null.
  function webUrl(t) {
    var abs = /^https?:/i.test(t) ? t : /^(www\.)?polymarket\.com([\/?#:]|$)/i.test(t) ? "https://" + t : "";
    if (!abs) return null;
    try { var u = new URL(abs); return /^https?:$/.test(u.protocol) && u.hostname ? u : null; } catch (e) { return null; }
  }
  function knownTitle(slug) {
    var a = $$("a[href][title]").filter(function (el) { return el.getAttribute("href") === "/markets/view?slug=" + slug; })[0];
    return a ? a.getAttribute("title") : "";
  }
  function readBox(text) {
    var t = text.trim();
    if (!t) return null;
    if (looksSecret(t)) return { secret: true };
    var u = webUrl(t);
    if (u && /^\/markets\/view\/?$/.test(u.pathname)) {
      var s = u.searchParams.get("slug") || "";
      return SLUG_RE.test(s) ? { slug: s, friend: u.host !== location.host } : null;
    }
    if (u) {
      var segs = u.pathname.split("/").filter(Boolean), last = segs[segs.length - 1] || "";
      return /^(www\.)?polymarket\.com$/.test(u.hostname) && SLUG_RE.test(last) ? { slug: last } : null;
    }
    // A bare slug needs a hyphen (as on the server): "bitcoin" is a search.
    if (isHyphenSlug(t)) return { slug: t };
    if (/\s/.test(t) || !/^[A-Za-z][A-Za-z0-9+.-]*:|[\/.]/.test(t)) return { words: t };
    return null;
  }
  // One hint row from text and <b> parts, built as DOM (never as HTML).
  function hintRow(parts, enter) {
    var row = document.createElement("div"), label = document.createElement("span");
    row.className = enter ? "row go" : "row";
    parts.forEach(function (p) {
      if (typeof p === "string") { label.appendChild(document.createTextNode(p)); return; }
      var b = document.createElement("b"); b.textContent = p.b; label.appendChild(b);
    });
    row.appendChild(label);
    if (enter) { var key = document.createElement("span"); key.className = "key"; key.textContent = "Enter"; row.appendChild(key); }
    return row;
  }
  function initSearch() {
    var form = $("#pf-search"); if (!form) return;
    var box = $("#pf-search-q", form), hint = $("#pf-search-hint", form), paste = $("#pf-search-paste", form);
    function show(row) { hint.textContent = ""; if (row) hint.appendChild(row); hint.hidden = !row; }
    function refuseSecret() { box.value = ""; box.focus(); show(hintRow([SECRET_NOTE], false)); }
    function go() {
      if (looksSecret(box.value)) return refuseSecret();
      if (box.value.trim()) form.submit();
    }
    function preview() {
      var r = readBox(box.value);
      if (!r) return show(null);
      if (r.secret) return show(hintRow([SECRET_NOTE], false));
      if (r.words) return show(hintRow(["Search markets for “", { b: r.words }, "”"], true));
      var title = knownTitle(r.slug);
      var parts = title ? ["Open ", { b: title }] : ["Open market ", { b: r.slug }];
      if (r.friend) parts.push(" · from a friend’s link");
      show(hintRow(parts, true));
    }
    function pasteHint() { box.focus(); show(hintRow(["Press Ctrl+V (long-press on touch) to paste"], false)); }
    box.addEventListener("input", preview);
    box.addEventListener("focus", preview);
    box.addEventListener("blur", function () { show(null); });
    box.addEventListener("keydown", function (e) { if (e.key === "Escape") { show(null); box.blur(); } });
    // A typed key is caught before it reaches the URL bar or history.
    form.addEventListener("submit", function (e) { if (looksSecret(box.value)) { e.preventDefault(); refuseSecret(); } });
    // Ctrl+V of a key (the plain-http path) never lands in the box.
    box.addEventListener("paste", function (e) {
      var t = e.clipboardData ? e.clipboardData.getData("text") : "";
      if (looksSecret(t)) { e.preventDefault(); refuseSecret(); }
    });
    // mousedown, not click: the box would lose focus (and the hint) first.
    hint.addEventListener("mousedown", function (e) { e.preventDefault(); if (e.target.closest(".row.go")) go(); });
    paste.addEventListener("click", function () {
      // Only on https or localhost; elsewhere, or if refused, the user pastes by hand.
      if (!(navigator.clipboard && navigator.clipboard.readText)) return pasteHint();
      navigator.clipboard.readText().then(function (text) {
        var t = text.trim();
        if (!t) return pasteHint();
        if (looksSecret(t)) return refuseSecret();
        box.value = t;
        // Only a link or slug opens at once; other text waits for Enter.
        if (webUrl(t) || isHyphenSlug(t)) return go();
        box.focus(); preview();
      }).catch(pasteHint);
    });
    document.addEventListener("keydown", function (e) {
      if (e.key !== "/" || e.ctrlKey || e.metaKey || e.altKey || e.defaultPrevented) return;
      var modal = $("#pf-modal"), shareDlg = $("#pf-share");
      if ((modal && !modal.hidden) || drawerIsOpen() || (shareDlg && shareDlg.open) || phoneSheetOpen()) return;
      var t = e.target;
      if (t.closest && t.closest("input, textarea, select, [contenteditable]:not([contenteditable=false])")) return;
      e.preventDefault();
      box.focus();
    });
  }

  // ── paste a farm setup ──────────────────────────────────────────────────
  // A farm's "Copy for Discord" text, or a Polymarket event link, pasted
  // anywhere outside a text field (or into Find Markets' Paste setup box)
  // opens that market with Start farming filled in. It is POSTed with the
  // CSRF token, never put in a URL; /markets/paste only renders a page. A key
  // is never sent, and a paste over 4 KB is refused whole, never cut short.
  // Line breaks count once, as on the server.
  var PASTE_MAX = 4096;
  var PASTE_TOO_LONG = "That paste is too long for a farm setup (over 4 KB), so it wasn’t opened.";
  function hasEventLink(t) { return /polymarket\.com\/event\//i.test(t); }
  function pasteTooLong(t) { return new TextEncoder().encode(t.replace(/\r\n/g, "\n")).length > PASTE_MAX; }
  function postPaste(text) {
    // The logout form is on every page; the search box isn't (Settings).
    var csrf = $('form[action="/logout"] input[name="csrf"]'); if (!csrf) return;
    var f = document.createElement("form");
    f.method = "post"; f.action = "/markets/paste"; f.hidden = true;
    [["csrf", csrf.value], ["text", text]].forEach(function (kv) {
      var i = document.createElement("textarea"); i.name = kv[0]; i.value = kv[1]; f.appendChild(i);
    });
    document.body.appendChild(f);
    f.submit();
  }
  function initPasteSetup() {
    document.addEventListener("paste", function (e) {
      var t = e.target;
      if (e.defaultPrevented || t.isContentEditable || (t.closest && t.closest("input, textarea, select, [contenteditable]:not([contenteditable=false])"))) return;
      var text = e.clipboardData ? e.clipboardData.getData("text") : "";
      if (!hasEventLink(text) || looksSecret(text)) return;
      e.preventDefault();
      if (pasteTooLong(text)) return toast("Paste not opened", PASTE_TOO_LONG, "err");
      postPaste(text);
    });
    var form = $("#paste-setup-form"); if (!form) return;
    var box = $("#paste-setup-text", form);
    box.addEventListener("input", function () { box.setCustomValidity(""); });
    form.addEventListener("submit", function (e) {
      var secret = looksSecret(box.value);
      if (!secret && !pasteTooLong(box.value)) return;
      e.preventDefault();
      if (secret) box.value = "";
      box.setCustomValidity(secret ? SECRET_NOTE : PASTE_TOO_LONG);
      box.reportValidity();
    });
  }

  // ── copy a Polymarket link, or the market for Discord ───────────────────
  // A copy button with a Discord text copies in the format picked last from
  // its chevron menu ("web" or "discord") and shows that format's icon. Kept in
  // memory too, so picking works when localStorage doesn't.
  var copyAs = pref("pf-copy-as", "web") === "discord" ? "discord" : "web";
  var COPY_TITLES = { web: "Copy Polymarket link", discord: "Copy for Discord" };
  var COPY_ICONS = { web: "#i-globe", discord: "#i-discord" };
  function copyIcon(btn) { return btn.hasAttribute("data-copy-discord") ? COPY_ICONS[copyAs] : "#i-copy"; }
  function copyNote(btn, note) {
    btn.setAttribute("data-note", note);
    clearTimeout(btn._copyTimer);
    btn._copyTimer = setTimeout(function () { btn.removeAttribute("data-note"); btn.classList.remove("copied"); $("use", btn).setAttribute("href", copyIcon(btn)); }, 1500);
  }
  // Plain http is not a secure context: no navigator.clipboard there.
  function copyByCommand(text) {
    var ta = document.createElement("textarea");
    ta.value = text; ta.setAttribute("readonly", ""); ta.style.position = "fixed"; ta.style.opacity = "0";
    document.body.appendChild(ta); ta.select();
    var ok = false;
    try { ok = document.execCommand("copy"); } catch (e) { ok = false; }
    ta.remove();
    return ok;
  }
  // Last resort: show the text selected, for Ctrl+C. A textarea, so the
  // Discord text keeps its lines.
  function copyByHand(btn, text) {
    var old = $(".copy-fallback"); if (old) old.remove();
    var box = document.createElement("div");
    box.className = "copy-fallback";
    box.textContent = "Press Ctrl+C";
    var input = document.createElement("textarea");
    input.className = "input"; input.readOnly = true; input.value = text;
    input.rows = Math.min(8, text.split("\n").length);
    box.appendChild(input);
    var r = btn.getBoundingClientRect();
    box.style.left = Math.max(8, Math.min(r.left + scrollX, innerWidth - 336)) + "px";
    box.style.top = r.bottom + scrollY + 6 + "px";
    document.body.appendChild(box);
    input.addEventListener("blur", function () { box.remove(); });
    input.focus(); input.select();
  }
  function copied(btn) { btn.classList.add("copied"); $("use", btn).setAttribute("href", "#i-check"); copyNote(btn, "Copied"); }
  function copyText(btn, text) {
    var fallback = function () { if (copyByCommand(text)) copied(btn); else copyByHand(btn, text); };
    if (navigator.clipboard && navigator.clipboard.writeText && window.isSecureContext) {
      navigator.clipboard.writeText(text).then(function () { copied(btn); }, fallback);
    } else fallback();
  }
  function syncCopyButtons(root) {
    $$("button[data-copy-discord]", root).forEach(function (b) {
      b.title = COPY_TITLES[copyAs]; b.setAttribute("aria-label", COPY_TITLES[copyAs]);
      // Keyed on the icon, not the "copied" class: htmx's settle lends a
      // swapped-in button the old one's class for a moment.
      var use = $("use", b); if (use.getAttribute("href") !== "#i-check") use.setAttribute("href", COPY_ICONS[copyAs]);
    });
    $$("[data-copy-as]", root).forEach(function (i) { i.setAttribute("aria-checked", String(i.getAttribute("data-copy-as") === copyAs)); });
  }
  // Read at click time: the market page takes its Discord text from the
  // position panel, which refreshes, and its own (the link only) when the
  // panel has none.
  function textFor(btn, as) {
    if (as !== "discord") return btn.getAttribute("data-copy");
    var from = btn.getAttribute("data-copy-discord-from");
    var src = from && $(from);
    return (src && src.getAttribute("data-copy-discord")) || btn.getAttribute("data-copy-discord") || btn.getAttribute("data-copy");
  }
  function closeCopyMenus() {
    $$(".copy-menu:not([hidden])").forEach(function (m) {
      m.hidden = true;
      var more = $(".copy-more", m.parentNode); if (more) more.setAttribute("aria-expanded", "false");
    });
  }
  // Fixed, so a table's scroll box can't clip it; below its chevron, or above when
  // there's no room below.
  function placeCopyMenu(menu, more) {
    var r = more.getBoundingClientRect();
    var below = r.bottom + 4, above = r.top - 4 - menu.offsetHeight;
    menu.style.top = (below + menu.offsetHeight > innerHeight - 8 && above >= 8 ? above : below) + "px";
    menu.style.left = Math.max(8, Math.min(r.right - menu.offsetWidth, innerWidth - menu.offsetWidth - 8)) + "px";
  }
  function openCopyMenu(more) {
    var menu = $(".copy-menu", more.parentNode); if (!menu) return;
    menu.hidden = false;
    placeCopyMenu(menu, more);
    more.setAttribute("aria-expanded", "true");
    var current = $('[data-copy-as="' + copyAs + '"]', menu); if (current) current.focus({ preventScroll: true });
  }
  document.addEventListener("click", function (e) {
    if (!e.target.closest) return;
    var more = e.target.closest(".copy-more");
    var item = e.target.closest("[data-copy-as]");
    var wasOpen = more && more.getAttribute("aria-expanded") === "true";
    if (!e.target.closest(".copy-menu")) closeCopyMenus();
    if (more) { if (!wasOpen) openCopyMenu(more); return; }
    if (item) {
      var main = $("button[data-copy]", item.closest(".copy-split"));
      copyAs = item.getAttribute("data-copy-as") === "discord" ? "discord" : "web";
      setPref("pf-copy-as", copyAs);
      syncCopyButtons(document);
      closeCopyMenus();
      if (main) copyText(main, textFor(main, copyAs));
      return;
    }
    var btn = e.target.closest("button[data-copy]"); if (!btn) return;
    copyText(btn, textFor(btn, copyAs));
  });
  document.addEventListener("keydown", function (e) {
    var open = e.key === "Escape" && $(".copy-menu:not([hidden])"); if (!open) return;
    var more = $(".copy-more", open.parentNode);
    var hadFocus = open.contains(document.activeElement);
    closeCopyMenus();
    if (more && hadFocus) more.focus();
  });
  // Tabbing out closes it. A click elsewhere is handled above; a click on
  // something that takes no focus has no relatedTarget and is left to that.
  document.addEventListener("focusout", function (e) {
    var split = e.target.closest && e.target.closest(".copy-split");
    if (!split || !$(".copy-menu:not([hidden])", split)) return;
    if (e.relatedTarget && !split.contains(e.relatedTarget)) closeCopyMenus();
  });
  // Scrolling the window closes it. An inner box's scroll (a table's, or one
  // the page makes itself) keeps it open, moved along with its chevron.
  addEventListener("scroll", function (e) {
    if (e.target === document) { closeCopyMenus(); return; }
    $$(".copy-menu:not([hidden])").forEach(function (m) { var more = $(".copy-more", m.parentNode); if (more) placeCopyMenu(m, more); });
  }, true);
  // The Markets table refreshes every few seconds: hold the refresh while its
  // menu is open, so the menu isn't swapped away under the pointer.
  document.addEventListener("htmx:beforeRequest", function (e) {
    var open = $(".copy-menu:not([hidden])");
    if (open && e.target.contains && e.target.contains(open)) e.preventDefault();
  });

  // ── phone shell (below 1024 px) ─────────────────────────────────────────
  // There the sidebar is the bottom tab bar (phone.css) and its last entry,
  // More, is a <details>: open, the entries that are not tabs show as a sheet
  // above the bar. It closes on Esc, on a tap outside it, when the page is
  // left (Back must not bring the page back with it open) and when the window
  // grows to desktop width, where nothing draws it. Tab stays inside it. The
  // alerts list and the status list are sheets over a dimmed page there too:
  // a tap on the dimmed page only closes them, and Tab stays inside the first
  // and closes the second, which has no controls.
  var PHONE = window.matchMedia("(max-width: 1023px)");
  function closeNavMore(returnFocus) {
    var more = $("#pf-nav-more"); if (!more || !more.open) return;
    more.open = false; sheetGone();
    if (returnFocus) $("summary", more).focus();
  }
  // A sheet of the phone shell covers the page: nothing behind it takes a key.
  function phoneSheetOpen() {
    var more = $("#pf-nav-more");
    return PHONE.matches && ((!!more && more.open) || bellIsOpen() || stripMoreOpen);
  }
  function initPhoneShell() {
    var more = $("#pf-nav-more"), side = $("#pf-sidebar"); if (!more || !side) return;
    // A mouse drag from a sheet to the dimmed page (selecting an alert's text)
    // ends in a click on what holds both: the press says it began inside.
    var pressedMore = false, pressedBell = false;
    document.addEventListener("pointerdown", function (e) {
      var path = e.composedPath();
      pressedMore = path.indexOf(side) >= 0;
      pressedBell = path.indexOf(bellPop()) >= 0;
    }, true);
    document.addEventListener("click", function (e) {
      // Where the click was made, not where its target is by now: a control
      // in a sheet may have replaced itself already (the alerts' Retry).
      // A keyboard click (detail 0) has no press of its own.
      var path = e.composedPath(), pointer = e.detail > 0;
      if (more.open && path.indexOf(side) < 0 && !(pointer && pressedMore)) closeNavMore(false);
      // The dimmed page takes the tap (the bell itself is behind it), so a
      // click outside the alerts sheet is never on a control.
      var pop = bellPop(), bell = $("#pf-bell");
      if (PHONE.matches && bellIsOpen() && path.indexOf(pop) < 0 && path.indexOf(bell) < 0 && !(pointer && pressedBell)) closeBell(true);
    });
    document.addEventListener("keydown", function (e) {
      var modal = $("#pf-modal");
      if (!PHONE.matches || (modal && !modal.hidden)) return;   // the dialog handles its own keys
      if (more.open) {
        if (e.key === "Escape") closeNavMore(true);
        else if (e.key === "Tab") trapTab(e, side);
      } else if (e.key === "Tab") {
        if (bellIsOpen()) trapTab(e, bellPop());
        else if (stripMoreOpen) closeStripMore(false);
      }
    });
    window.addEventListener("pagehide", function () { closeNavMore(false); });
    PHONE.addEventListener("change", function () { if (!PHONE.matches) closeNavMore(false); });
  }

  // ── boot ────────────────────────────────────────────────────────────────
  function boot() {
    // First, so a failing init below can't leave the Top bar boxes hidden.
    syncStripBoxes();
    syncPrefSegs();
    normaliseRows(document);
    initTips();
    initModal();
    initDrawer();
    initMarketsBulk();
    initFarmsPhone();
    initPositionsCloseout();
    initCloseoutSync();
    initShare();
    initBell();
    initPhoneShell();
    mvInit();
    initMarketPhone();
    initStreams();
    syncExpiry();
    initAlertsSummary();
    initNotifyBulk();
    initSettingsPhone();
    initPicker();
    initSearch();
    initPasteSetup();
    initBrowse();
    initBrowsePhone();
    initWatch();
    startedToast();
    $$(".pf-feed").forEach(function (f) { syncFeed(f, false); });
    PF.relTime();
    PF.localTimes();
    setInterval(function () { PF.relTime(); PF.dayLabels(); }, 30000);
    document.body.addEventListener("htmx:afterSwap", function (e) {
      if (loadedOlder(e)) return;
      normaliseRows(e.target); PF.relTime(e.target); PF.localTimes(e.target); applyActivityFilter(); syncExpiry(e.target); chartHover(e.target); initRewardsCharts(e.target); syncCopyButtons(e.target);
    });
    // After the listener above: it still changes the heights of what came in.
    initHoldPlace();
    syncCollapseButtons(); chartHover(document); initRewardsCharts(document); syncCopyButtons(document);
    watchStripWidth();
  }
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", boot); else boot();
})();
