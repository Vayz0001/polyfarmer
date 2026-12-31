# Changelog

All notable changes to Polyfarmer are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). While Polyfarmer is in beta (0.x),
anything may change between releases.

## [Unreleased]

### Added

- **A phone layout, part 1: the shell.** Below 1024 px wide (phones, small tablets, a narrow browser window) the
  dashboard no longer shows the desktop page zoomed out. The engine and feed status stay in a row at the top with
  the alerts bell ("+N more" opens the rest as a sheet); the market box sits under it and scrolls away; the sidebar
  becomes a tab bar at the bottom (Overview, Farms, Find Markets, Rewards, More), and More opens Positions,
  Activity, Settings, the theme toggle and Log out. Everything that pops up comes up from the bottom as a sheet over
  a dimmed page: alerts, the edit-leg and Discord-alert drawers, confirmations, the share and close-out dialogs. A
  tap on the dimmed page only closes the sheet, and a confirmation ignores taps for half a second after it opens, so
  the second tap of a double tap can never confirm it. Buttons, inputs and tabs are at least 44 px high, inputs use
  16 px text (no zoom on focus on iOS), and the layout respects the notch and home-indicator areas. The sign-in,
  setup and launching pages fit a phone too. The pages' own content (tables, the order book, charts) is laid out for
  phones in the parts that follow; until then a wide table scrolls inside its panel. Nothing changes at 1024 px and
  wider, and nothing changes in what the dashboard sends to the bot.
- **A phone layout, part 2: the Overview.** Below 1024 px a pill in the page heading says how many legs are
  paused, and "Your book" shows each market's name in full with its legs under it. On a phone a leg takes two lines
  (the side with its bid, distance to mid and score, then its status) on fixed columns, so a status change moves
  nothing; from 480 px it is one line. The Rewards card fits the width and keeps its height while payouts load, and
  recent fills are two-line rows. Nothing changes at 1024 px and wider.
- **A phone layout, part 3: Farms.** Below 1024 px each market is a card with its legs as two-line rows. A leg's chevron
  opens its actions (Pause or Resume, Edit, Remove, Renew when it has expired) and the rest of its figures; the
  market's "..." button opens Pause both, Discord alerts, copy and the Polymarket link as a sheet. Open legs stay open
  across refreshes. Ticking markets brings the bulk bar up above the tab bar, and Clear keeps your place in the list.
  The bar, the sheet and the rows under them ignore taps for half a second after the bar or the sheet comes or goes,
  so the second tap of a double tap never pauses or renews anything. Nothing changes at 1024 px and wider.
- **A phone layout, part 4: Find Markets and the Watchlist.** Below 1024 px each market is a card with its name in
  full, its figures and labels, the star and Open. The filters open as a sheet from the bottom, with a title and a close
  button, and the page behind it stays where it was. Picking a market from a pasted link or event fits a phone too.
  Nothing changes at 1024 px and wider.
- **A phone layout, part 5: the market page.** Below 1024 px the page is one column: your farm on this market, the order
  book, the order form, the price chart, then trades and top holders. A bid row is thumb-high, and a tap on it only sets
  the price; a bar under the book shows that bid with its reward weight and takes you to the form. Live updates don't
  move the row under a held finger. Each leg's Pause or Resume, Edit and Remove say so in words, the price chart reads
  out the point you touch, and trades are two-line rows. Nothing changes at 1024 px and wider, nor in what an order
  sends.
- **A phone layout, part 6: Positions.** Below 1024 px each position is a card with its figures named, and what desktop
  only says on hover is written out: why a position can't be closed out, and when its cost isn't known. "Select all
  resolved" is a labelled tick box. The close-out dialog is a sheet whose buttons stay in view while its list scrolls,
  and a double tap can't press its confirm. Nothing changes at 1024 px and wider, nor in what a close-out sends.
- **A phone layout, part 7: Rewards.** Below 1024 px the page reads down: the figures, today by market as a card each,
  the daily payouts chart, then the payout calendar. A calendar day shows a rounded amount ("$26"), and a tap shows the
  exact one. Nothing changes at 1024 px and wider.
- **A phone layout, part 8: Activity and Settings.** Below 1024 px the activity filters are a switch over a rail of types,
  and a new event no longer moves the one you are reading. Settings starts with a jump to each of its six panels, the
  alerts per market are five thumb-high boxes under headings that stay in view, and what a save says shows as a toast
  when its panel's top is off screen. Nothing changes at 1024 px and wider, nor in what any form sends.
- **A phone layout, part 9: every page together.** Below 1024 px, what loads, fails or comes back above the screen no
  longer moves what you are reading, on every page. The second tap of a double tap that closes a sheet no longer
  presses what was under it. What the keyboard focuses is never hidden behind the status row or a bar at the bottom,
  and a screen reader reads each figure in a table with its name. Phones load two stylesheets instead of ten. Nothing
  changes at 1024 px and wider.
- **Search your farms, and "Last call".** The "Tracked markets" row on Farms has a search box: type words from a
  farm's name (any order, capitals and accents don't matter) or paste a Polymarket link, which finds that market's
  farm or every farm of that event. The Last call button shows the farms with a leg that has 24 hours or less left or
  has already expired, paused ones too; its number always counts all your farms. While you search or filter, the list
  changes only when you type, press a button or come back to the tab, so a refresh never puts another farm under your
  pointer. Back and Reload keep the search; the menu's Farms link shows everything. Select all now takes only the farms
  on the screen, and a ticked farm that gets hidden loses its tick, so Pause, Resume, Renew and Remove never act on a
  farm you can't see. The bulk bar's "Renew expired" is now "Renew": it also takes the selected legs with 24 hours or
  less left, never makes a farm end earlier, and leaves an open order where it is.
- **"Whales": farms where one holder is worth more than your Min depth.** A second button beside Last call on Farms
  shows the farms with a leg whose biggest other holder has more, in dollars at the best bid, than the leg's Min depth.
  While it is on, that amount stands in amber under Min depth (on a phone after the distance, or in its place where
  there is no room for both), and hovering it shows the comparison. Your own wallet and Polymarket's burn wallet don't
  count, and a leg with Min depth off is never listed. The holders come from Polymarket's public data only while the
  Farms page is open, at most every five minutes; until they are known the button shows "–", never a 0. It only informs:
  no order, pause, alert or setting changes because of it.
- **A watchlist on Find Markets.** Every row has a star beside Open: click it (or press Space or Enter on it) to keep
  the market on your watchlist, click again to take it off. A filled amber star is a watched market; its tooltip says
  "Add to watchlist" or "Remove from watchlist". Above the table, an "All markets | Watchlist N" switch shows either
  the usual list or only your starred markets, with the same columns and figures read from Polymarket when you open
  the tab (nothing is polled in the background). The tab is kept in the page link (`?tab=watchlist`), so a reload or
  a bookmark opens it again. Search and sort work on the Watchlist tab; the Filters button and the filter chips are
  hidden there, so a filter can never hide a market you starred. Taking a star off on the Watchlist tab removes the
  row, and an empty list says how to add one. A market Polymarket no longer pays rewards on stays on the list: its
  row is dimmed and reads "Rewards ended" where its end date was. The list is saved on the bot, in `watchlist.json`
  beside markets.json (up to 200 markets: condition id, slug, question, image, outcome names and when it was added),
  so it is the same in every browser and survives a restart: the count on the switch is read again with the
  Watchlist tab's rows, so it follows a star set in another browser tab. The star sends only which market it is; the
  question, image and outcomes are read from Polymarket by the bot. If the list is full, the market can't be found,
  the file can't be saved or it didn't load at startup, a toast says so and the star stays as it was. The same star
  is at the top of a market's own page (the one Open leads to), before the Polymarket button, so you can add the
  market or take it off there too, whether or not it has a reward program. There are no alerts, no sidebar entry and
  no new columns: starring a market changes nothing about your farms.
- **An alert when a farmed market leaves Polymarket's rewards program.** While the engine runs, it reads each farmed
  market's public reward config (`/rewards/markets/{condition_id}`, no credentials), one market at a time: each at
  most once every 10 minutes, the reads spread over the 10 minutes (at least 2 s apart), with a 10 s time limit each.
  A failed read, a 429 or a read past its limit never counts as leaving: it starts that market's count again, and the
  next read waits at least 1 minute, doubling up to 30 minutes (never less than the usual spacing). After two clean
  empty answers in a row, the Activity feed (and Discord, under the market's "Pauses & expiry" switch, whose tooltip
  now says so) says once "Rewards ended · <leg>: Polymarket no longer pays rewards on this market (it may have
  closed). The leg stays active until you pause or remove it." Only unpaused, unexpired legs are counted as active ("1
  of its 2 legs stays active…", "The leg is paused."). Paused legs are watched; a market whose legs have all expired
  is not, until one is extended. A leg's expiry is yours (7 days by default, or never), not the market's end: a farmed
  market that closes before its legs expire answers the same empty list, so it is told once too ("it may have
  closed"). A market whose last leg expires or is removed while it waits for its turn is not read. A market removed
  and added again is still read at most once every 10 minutes. Several legs on one market get one alert. Nothing is
  paused or changed. The markets told are saved in `rewards_ended.json` beside markets.json (a list of condition ids,
  as zone.json), so a restart doesn't tell them again; a market seen back in the program is told again if it leaves
  again. A market no longer farmed is forgotten. If MARKETS_FILE or ALERTS_FILE names that file, the watch doesn't run
  and an error alert says which setting to change.
- **A payout calendar on the Rewards page.** Beside the rewards chart, one calendar month (UTC) at a time, in
  Monday-first weeks: each paid day is a tile with the amount (in full; in the short form, "$12.3k", where that would be
  too small to read, with the full amount in its label) and a small bar. Tiles are green in seven shades scaled to the
  month, with the least and the most paid in the legend; a day with no payout is an empty "no payout" tile, and a payout
  of $0 or less a neutral one with its amount. Days not paid yet, or before the first payout, show only their number. It
  opens on the month of the latest payout. ‹ and › go one month back and forward, from the first payout's month to the
  latest, and "Latest" comes back from an older one; the arrows stay in place, and months of 4, 5 and 6 weeks take the
  same height. Above the grid: the month's total ("Paid so far" until it is over), the daily average and the best day,
  which starts selected. Click a day (or reach it with Tab, the arrow keys and Enter) for the weekday lens under the
  grid: that day against the daily average, and the last five of that weekday, from earlier months too, with their
  average. "Month | 30D" beside the title switches to the last 30 days in one grid, the same days and total as the
  chart's 30D: "Last 30 days · Nov 28 – Dec 27 · UTC" over their total, average and best day, shades scaled to them, the
  month named on the first day and on every 1st, and no arrows. When the first payout is less than 30 days ago it says
  how many days there are. "Month" goes back to the latest month, nothing under the calendar moves, and your choice is
  remembered in this browser. The latest month and the last 30 days redraw when a payout lands and keep the day you
  picked. It reads the payouts the chart already loads: no extra Polymarket call. A light theme has its own shades with
  the same contrast.
- **A "Today" range on the rewards chart.** The Rewards page and the Overview card switch between Today | 7D | 30D |
  All (7D still opens first; the range you pick is remembered). Today draws what has accrued since 00:00 UTC from the
  readings the bot takes once a minute: a green step line ending on the latest reading (Now, provisional), the rest of
  the day hatched, and a dashed even pace (the 7D daily average spread across the day) with how far ahead or behind it
  you are (or "on pace"). On the Rewards page "Days back 1–4" compares with earlier days at the same time of day; a day
  whose readings can't be read stays on the control, unavailable, and the comparison starts on the nearest day that can. A stretch with no readings (the bot was off) is a
  dotted join, marked "No samples", never a made-up value, and the readout says "no samples" there too. When the bot
  has taken no reading for over 3 minutes, its last one is named "Last reading" (in the headline too) instead of Now
  and the time since is a stretch without samples. A reading Polymarket revised down is drawn as it is. If today's readings can't be read
  (or the file holds no usable record of that day), Today says so instead of showing an empty chart. A wallet that earns before its
  first payout gets Today too. The Overview card's 30 s poll redraws it when a new reading lands (or once a minute
  while the readings are stale) and gets nothing otherwise.
- **The bot records "today so far" through the day.** While the engine runs, it reads today's accrued rewards (the
  "Today so far" figure) once a minute, from the moment the engine starts and again right at midnight UTC, and appends
  it to `<data dir>/today_samples.v1/<wallet>/YYYY-MM-DD.jsonl`: one file per wallet and UTC day, kept for 35 days. A
  failed read records nothing; on a 429 or repeated failures it waits longer (doubling up to 15 minutes) and goes back
  to every minute after a success. That one read a minute is now the only one: the Overview, Rewards, market and
  share-card figures show its latest value instead of asking Polymarket themselves, however many pages are open. Until
  its first reading they show "—" for a moment, and a value over 4 minutes old shows as "—" everywhere. The chart's
  Today range draws these readings.
- **Close out resolved positions from the Positions tab, gasless.** Tick resolved rows (or "Select all resolved"),
  then "Close out". A dialog shows what each one pays, checked on-chain, and the total. Nothing is sent until you
  confirm. The bot then redeems them through Polymarket's relayer in batches of at most 15, so Polymarket pays the gas.
  Winning positions pay pUSD into the wallet, and losing ones pay $0 and leave your list. While it runs, the rows say
  "Closing…". When it ends, a toast says how many closed and how much came in, and any row that wasn't closed stays
  with the reason. For now this works for Deposit Wallets, Polymarket's Gnosis Safes and Polymarket's Proxy wallets
  (email/Magic accounts), and for Polymarket's current (V2) positions only. A Safe must be the one Polymarket made for
  the bot's key: Safe 1.3.0, that key its only owner, no guard; the dialog checks each of these, and the bot checks
  them again before every batch. A Safe batch counts as closed only when its own transaction shows the Safe running
  it. A Proxy wallet must be the one Polymarket made for the bot's key, with Polymarket's own wallet code. Its batches
  go through Polymarket's relay hub. Before every batch the bot checks that the relay hub would accept it exactly as
  signed. A Proxy batch counts as closed, or failed, only from a transaction that asks the relay hub to run the
  batch's calls for the bot's key at the batch's nonce, signed with that key; it counts as closed when that
  transaction also shows the relay hub running it and the batch's positions leaving the wallet. A signed Safe or Proxy
  batch that never settled can still run. Until the Safe (or the relay hub) has moved past it, the dialog says
  "Earlier close-out" and won't start another. Other rows show why they can't be picked. With a plain key (no
  Polymarket wallet), the page says so in place of the checkboxes, and the dialog says "Can't close out with this
  wallet" with the reason.
- **New files in the data folder.** `data/builder.enc` holds the Polymarket builder key the bot creates the first time
  you close out, encrypted like `wallet.enc`. Polymarket's relayer needs that key. Revoke it at
  polymarket.com/settings?tab=builder. `data/closeout.json` records the latest close-out, so a restart can finish it.
  `data/closeout.lock` is empty; it only keeps two runs from working at once.
- **Three more share cards: Reaper, Owl and Horse.** A farmer under a straw hat in amber, a night owl in violet and a
  plough horse in ice blue, each on black. They show today so far, yesterday, the last 7 and 30 days, the APR when it
  is known, and your PolyRewards rank with its tier between two sprigs. They come after Poster, Harvest and Report in
  the Share pop-up.
- **Pick a share card by its picture.** The Share pop-up shows a small picture of every design under the preview, in
  place of the arrows and dots: click one to see it (the Left and Right keys still step through them). On a phone the
  pictures are a row that scrolls sideways. Share opens on the design you looked at last, also after a reload; the
  browser remembers it. The preview now fits the window's height, and "Copied" shows on its lower edge, so nothing in
  the pop-up needs scrolling to, on a phone on its side either.

### Changed

- **Rewards page layout: calendar and chart side by side, today's table under them.** The page used to read KPIs, Today
  by market, then the chart. Now the payout calendar and the rewards chart share a row (the calendar narrower) at
  every desktop width from 1024 px, sidebar open or folded, with equal heights; Today, by market follows at full
  width. Below 1024 px the three stack: calendar, chart, table.
- **The rank tier shows a tenth of a percent under 10%.** Rank 1,718 of 171,709 now reads "Top 1.1%", not "Top 2%".
  It still rounds up, so it never flatters, drops a ".0" ("Top 3%"), and goes from "Top 0.1%" to "Top 100%". From
  10% up it stays a whole percent ("Top 10%", "Top 37%"), and the top 1,000 still read "Top 1000". On the Rewards
  page, the share card and the daily summary.
- **Rewards charts: 7D, 30D and All, on the Rewards page and the Overview card.** Both open on 7D, per day. 7D is
  a line of the last seven paid days; 30D a line of the last 30, or the old bars (quieter, the latest 7 days wider
  and lighter) with "Line | Bars". On the Rewards page each is compared with the period before as a coloured dashed
  line, aligned day by day (untick it to hide it, or show up to 4 prior weeks or 30-day periods, each in its own
  colour and dash). A green "Now" dot shows today so far in its own lane on both pages, joined to the last paid day
  by a dotted line, marked provisional, and never counts in a paid total; it follows the 30 s refresh (and a new
  payout) and goes when there is no figure. All plots every payout
  since the first: by day up to 90 days, then weekly totals, with the all-time total, best day and best week.
  "Per day | Running total" (All: "Per week") draws the running total instead: on 7D and 30D from $0 on the first
  day, with the prior periods as running totals too, so you can see whether you are ahead of their pace. Every pick
  is kept in this browser. Hover, drag or tap a chart, or use the arrow keys, Home and End, to read each amount.
  Days stay UTC earned days; "Show as table" stays. The Overview card's 30 s refresh sends nothing while its chart
  is unchanged.
- **Positions: resolved positions are grouped and marked Won or Lost; a position with no known cost shows — instead
  of 0¢.** The table now has Open, Resolved · won and Resolved · lost sections instead of an orange "redeemable" tag.
  Won rows say how much there is to collect, and the header adds "To collect" when there is any. Lost rows of one
  event fold into one line with a "Show N" button. Shares from a split, which Polymarket has no entry price for,
  show — for the average and P&L instead of 0¢ and +$0.00.
- **Dashboard sign-in lasts 24 hours idle.** A signed-in session was meant to last 12 hours without activity, but
  after the first page load it dropped to the 30-minute limit for visitors who have not signed in. Signed-in
  sessions now stay valid for 24 hours without activity. Every request starts the 24 hours again, including
  stylesheets, icons and the sign-in page, which used to cut the session back to 30 minutes. The 7-day limit, the
  30-minute limit before sign-in and sign-out on restart are unchanged.
- **Trades panel: $25k+ and $50k+ size filters.** The minimum trade size choices on the market page are now $100+,
  $1k+, $10k+, $25k+, $50k+ and $100k+.
- **Alert colours mean the same thing everywhere.** Each alert now gets one of four levels from what happened, never
  from the words in its message: red "needs you" (errors, a cancel that can't be confirmed), amber "heads-up" (fills,
  auto-pauses, expiry, a lost connection), green "resolved" (the feed or heartbeat is back, or a cancel that couldn't
  be confirmed now is) and grey "routine" (placed, replaced, routine cancels, manual pause, resume or delete, bot
  start and stop). "Cancel confirmed" is marked as resolving in the alert log with a new optional `resolves` key,
  which older versions ignore; it still goes to Discord under the Orders toggle. The Activity page, the
  Overview feed, the Alerts window, toasts and Discord all use it. A routine depth cancel is no longer amber, a manual
  pause no longer looks like an auto-pause, and a fill is amber on Discord as in the app, instead of green. Only red
  and amber alerts count on the bell. With the default toast setting only they toast ("Everything" still toasts
  every alert, "Off" none). A red toast stays until you dismiss it, however many others arrive after it. A bulk
  Pause or Delete that couldn't be saved is now red. Each level also has its own shape, in rows and toasts, so colour
  isn't the only signal. The Activity filters are now All, Needs attention (red and amber) and Errors (red).
- **The bell is an inbox, and its count is the same on every device.** The floating Alerts window is gone. The bell
  now opens a panel right under it, with two tabs: "Needs you" (red and amber alerts, opened first when any are new)
  and "All", and a link to all activity. It closes with Esc, a click outside it or its close button, and no longer
  reopens by itself on the next page. The count on the bell is the red and amber alerts you haven't seen yet, however
  many routine alerts came after them, and it no longer resets when you change page. Opening the panel marks them
  seen once its list has loaded, and closing it marks what arrived while it was open, on every device at once: open
  it on the Mac and the phone's bell clears too. A panel left open marks nothing more by itself, so your other
  devices keep counting new alerts. The bot keeps when you last looked in a new small file, `bell.json`, in the data
  folder. Without it (a fresh install), the bell counts the last day's alerts only. If the list can't load, the panel
  says so with a Retry button, and nothing is marked seen.
- **Alert rows lead to their market, and Activity is readable on a busy bot.** An alert about a market the bot
  farms now links to that market's page, on the Activity page, in the bell's panel and on the Overview. Back-to-back
  routine order moves on one market and outcome (placed, replaced, cancelled, each within 5 minutes of the next) fold
  into one row, "Order moved ×18 · Yes 39→41¢ · <market>", that opens to show every event; a fill, anything that
  needs you, another market or a pause of over 5 minutes ends the run. The Activity page shows each alert's time on
  your clock (hh:mm:ss, the exact UTC time on hover), groups days by your own day instead of UTC's, says how many
  alerts it shows, and loads older ones 300 at a time with Load older, reaching into the rotated log. Back from a
  long time in the background, it reloads its newest alerts instead of leaving a gap. Order alerts now write two
  optional keys to the alert log, `outcome` and `price`, which older versions ignore.
- **Alerts use one word per thing.** The service is called the engine, the Farms page is named where alerts send you,
  and the old words are replaced: the titles "Order pulled" and "Order gone", the phrase "quote again", "WS" and
  "Bot". Reworded alert titles, old to new, for anyone searching logs:
  "Order replaced" → "Order moved"; "Order pulled" → "Cancelling order"; "Order gone" →
  "Order missing: leg paused"; "Paused" after a low balance → "Auto-paused: low balance"; "Paused" after three
  rejections → "Auto-paused: orders rejected"; "Auto-paused" → "Auto-paused: price moved"; "Can't confirm a cancel"
  and "Cancel unconfirmed" → "Cancel not confirmed"; "WS connected" → "Price feed back"; "WS disconnected (…) —
  cancelling N open orders" → "Price feed lost" over "Cancelling N open orders. Reason: …"; "Bot started" → "Engine
  started"; "Bot shutting down — cancelling open orders" → "Engine stopping" over "Cancelling open orders.";
  "Hourly summary: N active markets" → "Hourly summary: N active legs" (it always counted unpaused legs); a bulk
  "Deleted N market(s)." → "Removed N market(s).", and "Removed 1 market · <name>" when one market went and there is
  nothing else to say. An order placement now reads "Buy 212.5 Yes @ 40¢ · $85". Older lines in the log still load
  and read as before. On the dashboard, the Settings section "Whole bot" is now "General", the fills and positions
  tag "bot" is now "farmed", links say "Manage farms" and "All farms", and the Farms bulk bar's "Delete" button is
  now "Remove", as the row action and the alert already said.
- **The reward-zone fallback may place right next to the zone edge.** It used to keep a full tick of room inside
  the edge of the estimated reward zone. Now a new order may take any price strictly inside it. For example, with the
  zone edge at 14.5c it may now rest at 15c with enough depth ahead, where before it waited. A price exactly on the
  edge earns nothing, so it is still never used. With the switch off, nothing changes.
- **Switching Yes/No on a market page is instant.** The page's live order book now streams both outcomes, so the other
  side's ladder is already there when you switch: no grey "Loading", no reconnect. The price chart stays on screen
  until the new side's chart arrives.
- **Edit, Extend and a market's Discord alerts open on the click.** The side drawer used to wait for the bot's answer
  before it moved, a full round trip with no feedback. It now slides in at once, in 0.15s instead of 0.22s, with a
  placeholder until the form arrives. Closing it while it loads keeps it closed, and if the answer fails or takes
  over 15 seconds, the drawer says so instead of waiting for good. A save answered after you closed the drawer no
  longer reopens it or replaces what it shows now (the "Changes saved" message still appears), and double-clicking a
  button that opens it no longer closes it again.
- **Share cards show without the wait.** The Share pop-up loads the other designs once the first is in and keeps
  them for a minute, so switching between them, or opening it again, is instant; the card on show stays until the next
  is ready. With a mouse the copy is quicker too: it is prepared as the pointer reaches Copy image. A slow balance no
  longer holds a card up (it leaves the APR out). Closing and opening the pop-up quickly no longer leaves it empty.
- **Big screens are used in full.** Every page stopped at 1480 px, so a 1920 px screen showed an empty strip of 228 px and an
  ultrawide 1748 px. From 1536 px wide the pages now fill the window, and the room goes to more columns instead of
  longer lines. The market page shows the order book, trades, holders and the order form beside each other from 1800 px,
  with the book staying in view while you scroll; Settings has three columns from about there. From 2200 px the Overview puts
  the chart, the fills and the activity beside your book, and Rewards puts today's markets beside the calendar and the
  chart. Farms shares the room between its columns, Find Markets has Paste setup beside the title, Activity shows two to four
  lines side by side, and from 3000 px Farms, Find Markets, Positions and Recent trades show two markets side by side.
  Nothing changes below 1536 px.

### Fixed

- **"Today so far" no longer drops a market that leaves the rewards program during the day.** Polymarket lists only
  markets that offer rewards right now, so when one you farmed left the program its row vanished and today's total
  fell by what it had earned, though Polymarket still pays it. The bot now remembers each market's last row of the
  day and keeps counting it: every "today so far" figure (Overview, Rewards, the chart's Today range, the share card)
  includes it, and the "Today, by market" table shows it with its amount and a "No longer listed" tag ("—" for its
  share and daily rewards there, and for "Your share of today's rewards" in the market page's position panel:
  Polymarket no longer gives them). A market listed again shows its
  new row. The rows are saved beside the day's readings
  (`<data dir>/today_samples.v1/<wallet>/YYYY-MM-DD.rows.json`, owner-only, kept 35 days), so a restart during the
  day keeps them; each UTC day starts fresh. No extra Polymarket call. It is the bot's once-a-minute reading that
  keeps them, so pages show them with the engine on or off; only a dashboard run without that reading (the demo
  preview) shows the list as Polymarket gives it.
- **Today's chart labels its latest reading with the amount.** The label over Now (or over the last reading, once
  readings stop) showed its time ("16:09"), which the headline already gives, while every other range labels its
  latest point with the amount. It now shows the amount ("$30.86"), kept inside the chart and clear of the pace's end
  label at every size, up to amounts like "$1,234,567.89".
- **The rewards chart's labels stay inside the chart and clear of each other.** When the highest point was the
  latest (steady growth, say), its amount and Now's were drawn above the chart, over the "Per day | Running total"
  and "Line | Bars" switches, and could run into each other. The chart now keeps room above its highest point for
  them. When the two amounts would meet, Now's goes below its dot, or the last point's goes below that point. Dollar
  labels from $10,000 up are short and exact ("$12.5k", "$1.25M"), and the left margin widens to fit them. The
  readout wraps its longer lines on phones instead of running out of the chart, and while it is open the chart's
  amount labels are hidden. Dates under the chart no longer run into each other ("Dec 15Dec 16" on a two-week All):
  each chart shows as many as fit the narrowest width of its size (a phone, from 520 px wide, and on the Rewards page
  from 900 px), so a wide Overview card shows all seven days of 7D and a phone fewer.
  Small dollar labels show every decimal of their gridline ("$0.075", not "$0.08"). On narrow screens, the
  Rewards page's figures go onto a second line when they don't fit. This applies to the Rewards page and the
  Overview card.
- **The sign-in card fits phone screens.** On screens narrower than 428 px the sign-in, welcome and starting card
  stayed 380 px wide, ran off the right edge and the page scrolled sideways; it now shrinks to fit and stays centred.
  On touch screens the card's fields use 16 px text, so iPhones no longer zoom in when one is tapped. Desktop is
  unchanged.
- **Every leg's expiry is told once, on time.** A leg that was waiting (no order on the book) when it expired never
  got the "Expired" alert, in Activity or on Discord, although Farms showed it expired. It now does, saying "No order
  was resting". A leg with an order is cancelled and told at the second it expires, not up to 30 s later. Each expiry
  is told once: a restart stays quiet for an expiry already told, and tells once one that passed while the bot was
  off. Extending a leg tells its new expiry again. `markets.json` records which expiry was told (`expiry_told`) on
  legs that have one. On the first start of this version, legs that had already expired are recorded as told without
  an alert, and `data/expiry_told.v1` is written so that happens only once.
- **Discord alerts show a linked market title as it reads.** A title like "Will Anthropic (ANT) 2027 revenue be above
  $100B?" showed as `Will Anthropic \(ANT\) …`, because Discord shows a link's text without removing backslashes. The
  link text now has no backslashes. A title still can't add a link, mention or formatting: square brackets and the
  marks `` * _ ~ ` | \ `` show as lookalikes, and an invisible character breaks up mentions and web addresses.
- **Farms no longer jumps on a phone while a leg is open.** With a leg opened further up and the focus in the list,
  every refresh moved the page by the height of the open legs.
- **Farms no longer stands still for a moment at every refresh.** The whole table was drawn again every five seconds
  when a single number had changed, which held the page up for longer the more farms there were. Now a refresh draws
  only the farms that changed. When a farm is added, removed or moved, and after a button, the whole table is still
  drawn.

## [0.2.1] - 2026-12-12

### Added

- **Renew an expired farm in one click.** On Farms, an expired leg's Expires cell is now a small button with your
  default expiry ("3d", "7d", "∞" for no expiry, ...). One click sets it to expire that long from now and it farms
  again, without opening Edit. The bulk bar has "Renew expired": it renews only the selected legs that have expired
  and leaves the others as they are. A paused leg stays paused.

### Changed

- **With the reward-zone fallback on, an order moves up to the best safe price, after 5 seconds.** An order resting at
  a fallback price stayed where it was while it still earned, even when a higher price in the reward zone had enough
  depth ahead: it could sit a few ticks lower, and earn less, than a fresh placement (or a pause and resume) would put
  it. While the current order is still protected and earning, it moves up only after some higher price with enough
  depth ahead has stayed available for 5 seconds without a break, and then goes to the best such price at that moment
  (your price if safe, else the best fallback). This holds even when the book is quiet. Moving back to your price, and
  following the best bid up, used to be immediate on these markets. A move cancels the order, waits for the cancel to
  be confirmed, then places again, as any re-peg does. An order below your price that leaves the reward zone moves or is pulled without waiting. Moves down
  and pulls are instant. With the switch off, nothing changes.

- **Settings uses the width of the screen.** It was one 760px column on the left, which left the right half of a
  laptop screen empty. On wide screens it now has two columns: the bot's settings (Wallet, Defaults, Notifications)
  on the left, and this dashboard's (password, Display, Top bar) on the right. Very wide screens centre it. Defaults
  sit in a 2x2 grid, and checkbox groups sit on one row. Every setting and button is unchanged; below about 1440px with
  the sidebar open, it stays one column.

- **License: Polyfarmer is now under the GNU AGPL v3.0 (AGPL-3.0-only)**, from this version on. You can still run,
  change and share it freely, including running it for your own earnings. Anyone who distributes it, or lets other
  people use a changed version over a network, must give them its source under the same license. Versions up to and
  including v0.2.0 stay under the MIT license.

- **The share card's APR uses the capital you actually held.** The 7-day (or N-day) APR divided the window's
  payouts by today's balance, so a deposit or withdrawal moved it. The bot now records the wallet's balance every
  hour and keeps a daily average in `capital.json` in the data folder (last 40 days, per wallet). The APR divides the
  window's payouts by those daily averages; a day with no record uses today's balance, so the number is unchanged
  until history builds up. The Discord daily summary uses the same APR. Yesterday's return still divides by today's
  balance, and it now shows even when the APR can't be worked out.

- **A tick-size change on one market no longer slows every other market's next order.** When Polymarket rejected
  an order for a changed tick, the bot cleared the cached tick size, neg-risk flag and fee rate of every market, so
  each market's next order made extra reads. Now only that token's tick is read again. While that read is out,
  no order, price check or re-peg on the token uses its old tick: an order built during it is built again. If
  the read fails, every cache is cleared as before.

- **README: shorter top, an animated order-book example, new light and dark screenshots.** It also says orders are
  signed on your machine and lists Discord webhooks among outbound connections.

### Fixed

- **The depth ahead is checked again just before an order is sent.** After deciding a price, the bot can wait on
  Polymarket for the market's tick size or order type before it sends the order (usually a fraction of a second on a
  market's first order or after a tick change, up to about 45 seconds at worst). If the book thinned meanwhile, the
  order still went out and was only pulled once it landed. The bot now checks the depth ahead (other people's bids
  only, as always) once more just before sending: below the leg's minimum, nothing is sent and the leg quotes again at
  once from the book as it is now. Exactly the minimum still goes out. Legs with no minimum depth are unchanged.

- **Price charts load again.** Polymarket retired the price-history endpoint the market page used (it now answers
  410 Gone), so every chart said "price history couldn't be loaded". Charts now read the same history from Polymarket's
  Data API.

- **The "Resting at ... needs ..." text uses the same money format as the rest of the page.** It read "has
  $65940.30 ahead, needs $225000.00"; it now reads "has $65.9k ahead, needs $225.0k". Two different amounts that would
  both round to the same short form are shown exactly instead ("$224,960" and "$225,000"), so a shortfall never reads
  as met.

- **The sidebar's bottom buttons stay in place when it folds.** Collapse, Toggle theme and Log out moved down when
  the sidebar folded, because the "Self-hosted" note under them was hidden. The note now sits above them.

- **After a wallet switch, the old wallet's balance is never shown or recorded as the new one's.** The balance was
  cached under one fixed name, so for up to a minute after switching wallets in Settings, the top bar and Overview could
  show the old wallet's balance, and the hourly capital sample behind the share card's APR could record it under the
  new wallet. The balance is now kept per wallet. A read that was already running for the old wallet stays with that
  wallet, and the daily Discord summary and the share card take their balance and rank from the same wallet.

- **The Rewards page says Expired for a paused market past its expiry, like Farms.** It said "Paused". When every
  leg is past its expiry and no order is up, the row now shows Expired, with a small "paused" tag when every leg is also
  paused, so you can see that Renew is the next step. A market with an order still up says Pausing, as before.

- **A paused farm that runs past its expiry shows as Expired, with Renew.** It showed only "Paused", with plain
  "expired" text and no Renew button. Its status is now "Expired" with a small "paused" tag (on Farms, the Overview
  and the market page), and its Expires cell has the Renew button. Renewing moves the expiry and keeps it paused
  until you press Resume. Copy for Discord says "expired, paused".

- **No hours-old money in the three places that could still show it.** After hours away, the Overview's Positions
  value, its payouts panel (Yesterday, Last 7 days, Last 30 days) and the share card could show an old number as
  current. The Positions value and the payouts panel now show "—" and fill in by themselves, like the other tiles;
  the payouts panel also refreshes every 30 s, so it never contradicts the Yesterday tile. The share card waits at
  most 5 s for a new value (before: up to 30 s), then shows "—" instead of an old one.

- **Settings > Top bar boxes no longer stay hidden when a page script step fails.** The boxes were shown by the last
  startup step, so an error in any earlier step left the panel empty. They are now shown first.

## [0.2.0] - 2026-12-10

### Added

- **Choose what the top bar shows.** Settings > Top bar has a box for each item, grouped as Health (engine, feed,
  heartbeat, ping), Orders & markets (live orders, markets, paused legs, expired legs) and Money (balance, in orders,
  rewards today, yesterday's payout, positions value). The default bar is the same items as before, now with a
  separator between groups. Each change applies at once and is saved in this browser, and Reset to default undoes
  them. A gear at the end of the bar opens these settings. Hidden money items are not read from Polymarket or the
  chain. Items that don't fit move behind a "+N more" button, which opens a list of them.

- **Collapsible sidebar.** A "Collapse sidebar" row above Toggle theme folds the sidebar to its icons; » opens it
  again. Folded, hovering or tabbing to an icon shows its name. The choice is kept across pages and reloads, with no
  flash on load, and folding the sidebar in one tab no longer undoes a panel folded in another tab.

- **Filters on Find Markets.** A Filters button next to search and sort (with a count of the filters set) opens a
  panel: categories (any of crypto, politics, sports, finance, geopolitics, tech, economy, elections, world, weather,
  pop culture), the Yes price in cents (the first outcome's price, "Yes" on most markets), minimum 24h volume,
  liquidity from and to, minimum daily rewards, the largest min size you can meet, time left before the market ends
  (any, 1, 7 or 30 days; a market without an end date passes), and hiding markets you already farm. Markets paying
  $0 a day are now hidden unless you tick "Show markets paying $0"; a page left short by hiding them links to the
  same view with them. Presets set a few at once: My picks (liquidity
  $10k–$100k, Yes 30–75¢, highest daily rewards first), Safe (at least 7 days left, Yes 10–90¢) and High reward
  (at least $100 a day, at least 1 day left). Every filter is in the page address, so Back, reload and a shared
  link keep it. Each one shows as a chip you can remove; Clear filters keeps the search and sort. A value that
  doesn't make sense (text in a number box, a minimum above its maximum) is left out and named. Filters Polymarket
  can't apply are checked here: the page reads on (up to 1,500 markets a request) until 30 match, and says how many
  it checked and hid ("Checked 1,500 markets, found 4. Load more to keep looking."). A new Liquidity column shows
  Polymarket's liquidity figure; a market without one is hidden, and counted, while a liquidity filter is set. If
  the liquidity lookup fails, the page says the liquidity filter was not applied.

- **Pause, resume or delete many farms at once.** Farms has a box on each market (all its legs) and one in the header
  for every market. A bar shows how many markets and legs are picked, with Pause, Resume and Delete; one action takes
  up to 100 legs, and a bigger selection is refused before anything changes. Pause goes at once; Resume and Delete ask
  first, naming the markets. Each market goes through the same steps as its own buttons: Pause saves every pick at
  once and cancels their orders, Resume checks each market first and skips (and names) one it can't restart, leaving
  it as it was, and Delete removes leg by leg, keeping, paused, any whose order can't be confirmed cancelled. Resume
  only restarts legs that were paused when you picked them: a leg already running keeps its retry back-off. Delete
  waits while the bot is still checking for orders left from its last run. A message says what was done; it stays,
  titled "Partly done", when something was skipped, kept or still being cancelled, and reads "Couldn't do that"
  when nothing changed. The Activity page gets one line
  per action; nothing goes to Discord for it, while fills and errors are sent as before.
- **Discord alerts as embeds.** Each alert is a small card instead of a "[WARN 05:19:41 UTC]" line: a coloured stripe
  (green for a fill, yellow for a pause, red for a problem, grey for the bot and orders, blue for the daily rewards), a
  short title, the market with a link to its page on your dashboard, one line of detail, the side (Yes/No) and Discord's
  own time, shown in each reader's timezone. Alerts that arrive together still come as one message. The daily rewards
  summary is a small table. Settings > Notifications has a "Dashboard address for links" box: empty uses this
  computer's dashboard address; enter your own (a domain or a Tailscale link) to open the links from elsewhere. The
  Activity page and the alert log keep their text as before.
- **Tick many alerts at once in Settings.** The per-market table of Settings > Notifications has a box at the top of
  each column (every market's Fills, Pauses, Orders or Errors), a box on each row (all four alerts of that market) and
  one for the whole table. They show half-ticked when only some are on. Nothing is saved until you press Save.
- **Discord alerts where you farm.** Each market on Farms and in the market page's "You're farming this" panel has a
  small bell that opens a drawer with that market's Discord alerts (Fills, Pauses & expiry, Orders placed & cancelled,
  Errors & rejections); the bell is highlighted when any are on. Start farming has a folded "Discord alerts" section,
  saved when you press Start; a problem saving it never stops the farm, it only shows a warning. "Save as my defaults"
  and Settings' defaults panel now keep the alerts a new market starts with (all off unless you choose). Markets farmed
  before this update keep their alerts as they were. Removing a market's last leg forgets its alerts. Without a Discord
  webhook, both places point to Settings > Notifications.
- **Paste a friend's farm.** Copy a farm with "Copy for Discord", and whoever pastes that message into their own
  Polyfarmer (Ctrl+V anywhere on the dashboard, or the Paste setup box in Find Markets) gets that market's page with
  Start farming filled in: side, size, bid, depth ahead, auto-pause, expiry and the reward-zone switch. Nothing is
  placed until they press Start, and every value goes through the same limits as typing it. A note lists what was filled
  in and which lines couldn't be read, without quoting them. If the pasted bid is at or above today's best bid, a
  warning says so. Only the first market in a paste is read, and a setup is only applied to the market it was copied
  from. A Polymarket link pasted alone opens the market with your usual defaults. The copied text now ends with the
  market's reward-zone switch ("Zone: yes" or "Zone: no").
- **Discord notifications.** Settings has a Notifications (Discord) panel. Paste a Discord webhook URL, send a test
  message, then pick which alerts go to the channel: per market (fills, pauses and expiry, orders placed and cancelled,
  errors and rejections) and for the whole bot (connection, engine, a daily rewards summary). Every per-market type
  starts off. The daily summary goes out once a day after yesterday's payout lands, with yesterday's rewards, the last 7
  and 30 days, return on capital, APR and rank. Alerts that arrive within 10 seconds of each other are sent as one
  message, and the last ones are sent on shutdown, after the orders are cancelled, within 4 seconds. The webhook is kept
  in `notify.json` in the data folder, readable by the owner only, and the page shows it with its token hidden. Only
  Discord webhook addresses are accepted. Messages never ping anyone, and market names are shown as plain text. If
  Discord says the webhook was deleted or not allowed, sending stops until a webhook is saved again.
- **Share your rewards as an image.** A Share button on the Overview rewards panel and on the Rewards page opens a
  pop-up with three card styles (Poster, Harvest, Report). Arrows or the arrow keys switch styles, and Copy image puts
  a 2400x1350 PNG on the clipboard. The card shows today so far, yesterday, the last 7 and 30 days, a 30-day chart,
  your PolyRewards rank, and yesterday's return on capital (yesterday's rewards over your available balance) with its
  APR. Anything not known yet shows as a dash, never as $0.00.
- **Why a leg is waiting.** Farms and the market page's position panel show why a leg has no order (for example "Only
  $73.00 ahead at 15¢, needs $250.00") and when a bid rests below your price (for example at a reward-zone fallback).
- **Reward-zone fallback switch on the dashboard.** Start farming and Edit have a "Reward-zone fallback" box, one per
  market and off by default. When the depth ahead at your distance is too thin, the order may rest at a farther tick
  that still earns rewards, and comes back when depth recovers. Both sides of a market share the switch; it survives
  restarts and resets when the market's last leg is removed. Farms and the market page tag those legs "zone".
- **More from the market page's trades box.** "Load more" adds the next 10 trades. Next to the size filter, Buy / Sell
  and the market's outcomes (for example Yes / No) filter the list, and Newest / Biggest sorts it. Biggest sorts the
  trades already loaded, since Polymarket lists trades newest first only. A page that fails to load keeps the rows
  already shown and offers a retry.
- **Rewards page: payout bars show amounts and dates.** Each paid day in the 30-day chart shows its amount above the
  bar and its date below; days before the first payout are left out. The KPI tiles line up whether or not the rank
  badge is shown, and the PolyRewards link is no longer cut off.
- **Reward-zone switches are saved in `zone.json`.** Groundwork for the per-market reward-zone switch: the switches are
  kept in `zone.json` beside `markets.json`. Without the file the zone stays off on every market, as before. A file the
  bot can't read stops startup with a message naming it, and so does a `MARKETS_FILE` or `ALERTS_FILE` setting that
  points at that same file. Turn it on per market with the "Reward-zone fallback" box in Start farming or Edit.
- **Farms and Find Markets in the sidebar.** The sidebar's "Markets" is now "Farms", and "Find Markets" has its own entry
  next to it. Market links in Find Markets open in a new tab, so the search results stay where they are.
- **API ping in the status strip.** Next to the heartbeat, the strip shows how long Polymarket took to answer the bot's
  last heartbeat, with a green / amber / red dot (under 100 ms / up to 300 ms / over 300 ms). It shows "—" until a
  heartbeat is answered, and again once the last answer is 10 seconds old or the heartbeat is paused. Measuring it adds
  no new call to Polymarket and no extra wait on the bot's state.
- **Copy for Web or Discord.** A small menu next to each "Copy Polymarket link" button (market page and Markets rows)
  offers a globe (Web: the link) and the Discord logo (Discord: a farming summary). The Discord text starts with the
  link in triple backticks (no preview), then two lines per leg: size, shares, side and price (or status, in italics),
  then a quoted line (`> `) with depth, volatility filter and expiry as a Discord timestamp, so each reader sees it in
  their own time zone. Today's rewards come last, also quoted. A market you don't farm copies only its link. Market
  labels are escaped, so they can't break the formatting or ping anyone. The last choice becomes the button's default,
  and on the market page the summary follows the position panel, so a pause or edit shows at once.
- **Search box in the top strip.** Paste or type a Polymarket link or market slug, a friend's dashboard link (only its
  market is kept, and it opens on your own dashboard), or plain words to search markets. Paste opens a link at once;
  other text waits for Enter. What you type is sent in the request body, so it never lands in the address bar, and a
  wallet key is never pasted or sent. Settings has no search box. Market pages and Markets rows get a "Copy
  Polymarket link" button, and the Alerts bell is now an icon.

### Changed

- **The share image's APR is the 7-day average.** It used to be yesterday's payout over the balance times 365, so
  one good or bad day swung it. It is now the last 7 whole UTC days' payouts averaged, over the available balance,
  times 365 ("40% 7-day APR"). With less than a week of payouts it averages the days there are and says so
  ("4-day APR"). The return on capital yesterday is unchanged, and the daily Discord summary uses the same APR.

- **Pause and a live Edit send the cancel before the save.** Pause (row, group, bulk) and an Edit that cancels a
  live order used to save markets.json first and cancel after; now the cancel goes out while the file is written.
  If the save fails, the legs stay paused (an Edit keeps its new values and is paused too, so nothing is placed on
  settings that weren't saved), and the message says so: "N legs are paused now, but this wasn't saved: a restart
  uses the last saved settings.", with any cancels still being confirmed and orders that had filled. It is also
  written to Activity. The next save writes it. Resume and other Edits still save first and undo on failure.

- **A both-sides Start reads its two books at once.** It read the Yes and No books one after the other, each with an
  8 s limit; now both at the same time, so a Start answers about twice as fast. A refusal on the chosen side answers
  without waiting for the other book. Messages and checks are unchanged.

- **A Start wakes the bot at once.** Saving a new leg on a market whose book was already watched didn't wake the
  quote loop, so the first order waited for the next book update, nudge or 30 s timer. Start now wakes it, as Edit
  and Resume already did.

- **The first market's feed starts at once.** With no market farmed, the order-book feed checked for one every
  3 s, so the first Start could wait up to 3 s before the bot saw its book. It now wakes as soon as a market is
  added. It still never connects with no markets.

- **An auto-pause sends its cancel before it saves.** When a leg auto-pauses (best bid moved past its volatility
  limit), its order is now claimed and cancelled first and markets.json is saved after, instead of waiting for the
  save before cancelling. A Resume that wins in between gets no "Auto-paused" alert. If the bot crashes between
  the cancel and the save, the leg is unpaused on disk.

- **Every alert knows its type and market.** Each alert now records what it is about (a fill, an order placed or
  cancelled, a pause, an expiry, a rejection, a connection problem, the engine, a summary) and, when it concerns one
  market, that market's condition id. Activity sorts alerts by that type instead of guessing from the text. Lines
  already in the alerts file have neither and still show as before.
- **Overview and Positions show their numbers at once.** Portfolio value, recent fills and the Positions table show
  the last value they fetched straight away and refresh it in the background, instead of waiting on Polymarket each
  time it went stale. A value more than a minute old, or a first visit, still waits for a fresh one.
- **The browser keeps the dashboard's styles and scripts.** Pages link `app.css`, `app.js`, `htmx.min.js`, `theme.js`
  and `launch.js` with a version taken from their content, and those links are cached in the browser for a year, so a
  page change no longer asks for them again. A new release changes the version, so the browser fetches the new file.
- **Exact balance.** The top bar's Balance and Overview's "Available balance" show the amount to the cent with
  thousands separators, and cents only when there are some: "$1,000", "$1,325.35", not "$1.3k".

### Fixed

- **No hours-old money numbers after a long absence.** Coming back to the Overview after hours away showed the
  Rewards today total (and yesterday's payout and the balance) from the last visit until a reload. A number older
  than 4 cache lifetimes is no longer shown: the tile shows "—" and fills in by itself about 2 s later, without a
  reload. A failed read stays "—" (never $0 or the old number) and is retried after a short cooldown. The other
  tiles and the status strip never wait for these reads.

- **Last plain-error and edge-case fixes.** Positions, Rewards, payouts, Activity and the heartbeat alert no longer show
  raw upstream errors, and error text is shown without order hashes, at most 300 characters, with "<" kept as text. A
  live order that earns nothing under Polymarket's two-sided rule shows "Live · not earning" with the reason. A market
  link with a blank or out-of-range outcome shows an error instead of an order form. Both sides needs at least $0.02
  in all, so each leg gets at least $0.01. Two legs on the same outcome refused in the same words both get an alert.

- **Errors read plainly.** Placement failures in Activity, the alerts window and Discord showed raw request lines,
  JSON and order hashes; they now show what Polymarket said. A bad or missing market link, an unreadable outcome, a
  reload of a pasted setup (which gave a bare "405 Method Not Allowed") and failed Find Markets, trades and chart
  loads now show the dashboard's own message, with Retry where it helps. A link carrying something shaped like a
  wallet key is refused before any lookup. Two legs of one market refused in the same words are both reported. Find
  Markets no longer lists markets that have already ended.

- **Order sizes from $0.01, pasted and copied exactly.** The order form, Edit and saved defaults required at least $1
  while the bot itself accepts smaller orders, so a leg under $1 couldn't be edited at all. Sizes from $0.01 are now
  accepted everywhere (Polymarket's own minimum is still checked when you start or edit), and Edit keeps a Both sides
  leg such as $5.005. A pasted setup whose size can't be used, or whose leg line is damaged, now leaves Size empty and
  says why next to it, instead of opening the order form at your $100 default. Copy for Discord writes exact size,
  depth and auto-pause ($1,050.00, not $1.1k), so pasting it back gives the same setup; older short copies still
  paste. Error messages for size, depth, distance and auto-pause now state the range they accept.

- **Status words say what they count and never promise "no order" too early.** Rewards showed a market as Paused
  ("no order") as soon as its legs were paused, while a cancel could still be waiting for Polymarket's confirmation. It
  now says Pausing until no order can be resting; Paused, Waiting and Expired only show once none can. Farms and the
  market page said "Pause both" / "Resume both" for any number of legs while acting on all of them: they now say
  "Pause both" for two legs and "Pause all 3" for more. The status strip read "Markets 2 (3 paused)", mixing markets
  with legs: it now reads "Markets 2 · 3 legs paused", and the Overview says "no legs" instead of "all legs active"
  when there are none. A live order outside the reward zone showed a green "Live" pill while earning nothing: it now
  shows "Live · not earning" in the warning colour. The Farms column "Depth ahead" showed your minimum setting, not the
  depth in the book: it is now "Min depth", with a tooltip saying so.

- **The order book's Total $ is right when prices are grouped.** With 1¢, 5¢ or 10¢ grouping, the running dollar total
  multiplied each bucket's shares by the bucket's rounded price, so bids grouped into the 0¢ bucket counted as $0 and
  asks were overstated; the same book showed $6.1k, $3.9k or $1.7k depending on the grouping. Each bucket now adds what
  its orders are actually worth, so switching the grouping no longer changes the total.

- **Orders on Polymarket's newer markets are accepted.** Some markets (Polymarket's "V2 position" markets) refused
  every order with "invalid POLY_1271 signature: signature does not match order hash", so those legs paused after
  three tries. Their orders must be signed for Polymarket's newer exchange. The bot now asks Polymarket once per
  market which kind it is, and signs each order for the right exchange; other markets are signed as before. If
  Polymarket can't say, nothing is placed and the bot tries again a little later, as when Polymarket is down: the leg
  is never paused for it, and after five tries in a row the "Can't place" alert says so, with Polymarket's answer.
  The order library (polymarket_client_sdk_v2) moves from 0.7.0 to 0.9.1 for this.
- **Open orders are still listed after Polymarket's December 14 change.** From December 14, 2026 Polymarket refuses
  to list a market's open orders by token alone ("asset_id requires market"), which would have failed the startup
  check, every order check and the shutdown sweep. The bot now names the market with the token, looked up once per
  token and shared with the check of which kind of orders the market takes. If the market can't be looked up, that
  listing fails as before when Polymarket is down: nothing is taken for "no open orders".
- **Find Markets: "Spread now" is green only inside the reward zone.** Polymarket sends the spread as a price and
  the zone in cents, and the two were compared as they came, so almost every market showed green, even a 100¢ spread
  against a ±4.5¢ zone. They are now compared in cents.
- **Leftover Discord alerts are cleared at start.** Alerts kept for a market you no longer farm (removed before
  removing a market forgot its alerts) are forgotten when the bot starts, so Settings > Notifications no longer lists
  them as "not farmed".
- **The dashboard stays steady while it refreshes.**
  - A click on a bid in the live order book is no longer lost when the book updates mid-click: updates wait until the
    mouse or finger is released, and rows change in place.
  - Help tooltips stay open while you read them.
  - A refresh that brings nothing new leaves the panel alone, so hover and selection survive.
  - Switching Yes/No dims the old book and chart until the new outcome's data arrives.
  - Hidden tabs stop polling and catch up once when you come back.
- **Scoring ✓/✗ marks no longer blink.** Each live order keeps its own Polymarket verdict: a repriced order is looked
  up on its own while the others keep their marks, and a failed check keeps the last marks for up to a minute.
- **Farms and Overview tables hold still.** Columns have fixed widths, so a status pill or a score changing no longer
  shifts the row, and Farms fits a 1280px screen without scrolling sideways. On Farms the reason a leg is waiting moved
  from a line under the status into the status pill's tooltip; the market page card still shows it.
- **Pages hold still while they load.** Rewards "Today, by market" starts with one placeholder row per market, so
  "Daily payouts" below it no longer jumps down, and a farmed market's page shows its position card at once instead
  of pushing the order form down.
- **Find markets keeps up with typing.** A new search, sort or direction cancels the one in flight, so results for
  older text never show up late. The results dim while a search runs, and Load more waits for the new results. Rows
  without an image line up with the others, and long names wrap to two lines.
- **Positions refreshes every 15s, as it says.** The selected tab refreshes on its own and after the bot acts; a reply
  for the other tab can no longer replace the one you chose.
- **Small fixes.** The empty rewards chart's message is no longer squashed. The market page header has no stray dot
  when it wraps. Edit selects the size, so typing replaces it. The Overview heading's live-order count follows the
  status bar.
- **Farms rows stay two lines tall again.** The fixed-width Farms table left the Distance column too narrow, so a
  leg with its ± and zone tags grew to four lines, and the market name stopped at a set width next to an empty gap. The
  name now fills its column, and Status, Side, Size, Distance and Depth ahead fit their longest values (a "Cancelling"
  pill, a team name, ~250000 shares, ±12.345¢ with zone) within two lines. A long outcome name is cut with "…" and
  shown in full on hover. Overview "Your book" gets the same Status and Side fixes.
- **The top bar shows the balance at 1280px.** On a 1280px screen the status strip cut off Balance (and sometimes
  Markets). The search box now gives way first, so every status item stays in view, even while the feed reconnects.
- **Buttons win over a refresh.** Pause, Resume, Remove and "pause both" cancel a table refresh that is still on its
  way, refreshes wait until the action's answer is in, and two quick actions no longer cancel each other.
- **Dependency check passes again.** `pin-project-lite` (pulled in by axum, tokio and alloy) yanked every release up to
  0.2.18 for a macro bug that accepted code breaking the pin drop guarantee. The lockfile moves to the fixed 0.2.19.
  It is younger than the 7-day minimum, so this is a one-off exception the owner approved after a source review.
- **Rewards, balances and fills round instead of cutting digits.** Your market reward share matches the Rewards table.
  Market earnings, the Overview reward KPIs, and fill amounts round to cents. The status bar balance matches the
  Overview balance tile, and fills show full share counts like "16,013.50".
- **The copy menu arrow looks like an arrow.** The button that opens the Web / Discord copy menu (Farms rows and the
  market page) showed a tiny triangle that read as a dot; it is now a down chevron like the other icons.
- **Top holders no longer lists Polymarket's burn address.** In multi-outcome markets, No shares that people convert away
  are sent to a burn address and can never move again, so it showed up as a huge No holder. It is left out now, as on
  Polymarket, and the list still shows 10 real holders per side.
- **More dashboard numbers are rounded instead of cut short.** Position sizes show full share counts like the order book
  ("12.99", "16,013.50"); the Rewards table's share, the positions P&L % and the rewards chart tooltips round instead of
  dropping digits ("4.13%", "-26.4%", "$1.24"), a small loss keeps its minus sign, and trade and holder share counts just
  under a million show "1M" instead of "1000k".
- **A cancel confirmed only on its retry no longer delays the next order by up to 30 seconds.** When a cancel's first
  answer is unclear, the bot retries it on its 30-second timer. When that retry confirmed the order gone, the leg
  waited for the next book update or timer tick before quoting again. It now quotes again at once.
- **What a fill leaves of a cancelled order no longer counts as other people's depth.** After a partial fill the bot
  cancels the rest of the order, but for a moment the market feed can still show those leftover shares at the order's
  price. The bot could count them as someone else's bid and place on that outcome one tick below them, with nothing
  really in front of it. A cancelled order now counts as yours until its price level leaves the book, for 10 seconds at
  most. While other people bid at the same price, the bot may wait up to those 10 seconds (on a quiet book, until its
  next check) before placing on that outcome.
- **Prices show the way Polymarket shows them, never cut short.** Prices were cut to one decimal, so on markets that
  move in 0.01¢ steps different book levels all read the same (4.55¢, 4.56¢ and 4.59¢ all showed "4.5¢"), and 1¢
  markets showed a useless ".0". Prices now use the market's own steps ("61¢", "45.4¢", "4.55¢"), rounded, and a
  midpoint keeps the half cent it needs ("64.5¢"). The order book shows full share counts ("16,013.50") and rounded
  running totals.
- **Start refuses an order too small for Polymarket.** It now checks each side's shares, at the price the order would
  rest at, against the market's minimum order (5 shares on most markets) and says how much to enter. Before, the leg
  was saved anyway, Polymarket rejected its order three times and the bot paused it.
- **An order still being cancelled no longer counts as other people's depth.** With two legs on the same outcome,
  one leg's order that was being cancelled (sent but not yet confirmed, which can take 30 seconds or more) counted as
  depth ahead of the other leg, which could then place with less real depth in front of it than you set. It now
  counts as yours, at the price and size it was placed with, until Polymarket confirms it gone.
- **A cancelled order no longer counts as depth while the market feed still shows it.** After Polymarket confirmed a
  cancel, the bot could re-place at once while its live copy of the book still showed the old order, and count that
  order as other people's depth ahead. It now keeps treating it as yours until the feed shows it gone, for 10 seconds
  at most.
- **Shutdown waits for every order placement still in progress.** If a leg was paused, expired or removed while its
  order was being placed, shutdown didn't wait for that placement, so the order could land after the final cleanup and
  stay on the book after the bot stopped. Shutdown now waits for it (as long as a placement may take, up to 16
  seconds), and the order it returns is cancelled.
- **Live updates stop when you sign out.** An open page kept receiving alerts, status and the market's order book
  after you logged out, changed the password on another device, or the session expired. The streams now end within
  10 seconds, and the page goes to the login screen.
- **A paused leg whose order is still on the book says "Pausing".** It used to say "Paused: no order" while
  Polymarket hadn't yet confirmed the cancel, so a real order could be resting behind that label. It now shows
  "Pausing" until the order is gone. The "Paused" hint also says that Activity tells you why the bot paused a leg.
- **The alert says plainly when Polymarket rejects an order as too small.** Your size is in dollars, so a higher
  price can drop an order under Polymarket's share minimum, and the leg pauses after three rejections. The pause
  alert now starts with "Order too small: 4.88 shares, below Polymarket's minimum. Raise the size in Edit.",
  then gives Polymarket's own message.
- **A missing `master.key` no longer gets silently replaced.** If `master.key` was gone but `wallet.enc` was still
  there (for example after a partial restore), the bot made a new key that couldn't unlock the wallet, then stopped
  with an unclear "decrypt failed" error. It now stops at startup and says to restore `master.key` from the same backup
  as `wallet.enc`, or to delete `wallet.enc` and enter the wallet again.
- **Edit checks Polymarket's minimum order size too.** Changing a leg's size or distance now checks its shares at the
  live best bid against the market's minimum (5 shares on most markets) and says how much to enter, like Start.
  Before, a too-small edit was saved, Polymarket rejected the order three times and the leg paused.
- **With `DATA_DIR` set, your legs and alerts now live there too.** `markets.json` and `alerts.json` stayed in
  `./data` even when `DATA_DIR` pointed elsewhere, splitting the bot's files across two folders. They now default to
  `DATA_DIR` (`MARKETS_FILE` and `ALERTS_FILE` still override). If your `markets.json` is still in `./data`, the bot
  stops at startup and says to move it; an `alerts.json` left there only gets a warning. Nothing is moved for you.
  Without `DATA_DIR` nothing changes.
- **The market page no longer shows the other outcome's order book after a quick Yes/No switch.** A slow reply for
  the outcome you had just left could replace the ladder of the one you switched back to, so clicking a level priced
  the wrong outcome.
- **When the market page's live order book drops, it really refreshes until it's back.** It said "polling" but
  froze once the live stream had failed after working. It now refreshes every 3 seconds, one request at a time (given
  up after 15 seconds, so a slow server can't tie up the browser's connections), and shows "live" again when the
  stream returns.
- **A click on the previous outcome's order book no longer prices your order.** Right after switching Yes/No, the
  old ladder stays on screen until the new one loads; clicking one of its rows put that outcome's price into the
  order form. Those clicks are now ignored until the right ladder is shown.
- **Edit and Start refuse a distance or price between the market's ticks.** Edit accepted e.g. 1.55¢ on a 1¢ market,
  and Start an off-tick price, and the order then quietly rested one tick further from the best bid than typed. Both
  now say which steps the market allows, and the Edit box steps by the market's tick. A leg already saved off-tick can
  still save other edits.
- **Re-pegs and dashboard changes no longer re-list every market's open orders.** Each re-peg, resume or edit made
  the bot list the open orders of every farmed market, so many re-pegs at once sent a burst of requests to
  Polymarket. That check now runs on the 30-second timer only; quoting still reacts at once.
- **Corrected the docs on reqwest.** They said the Polymarket SDK pins our `reqwest`; it doesn't: we use 0.12 and the
  SDK uses 0.13, so the bot builds both. No dependency changed.
- **A Gamma lookup that never answers no longer freezes a market's dashboard data.** Market and event lookups now give
  up after 10 seconds. Before, a hung background refresh kept that market's zone and data stale until a restart.
- **A saved leg whose auto-pause could never trigger now loads paused and says why.** A leg in `markets.json` with an
  auto-pause limit but no starting best bid to measure from used to trade without that protection. It now loads paused;
  Edit repairs it by starting the limit from today's best bid (and refuses if the leg changed meanwhile, so a newer
  setting is never overwritten).
- **Legs that share an id in `markets.json` are kept apart.** They used to share one order status, and Remove deleted all
  of them. Each later copy now gets its own id and loads paused.
- **Pause both and Resume both act on every leg at once.** Pause both used to pause one leg, wait for its cancel on
  Polymarket, and only then pause the other, so the bot could place a new order for the second leg in between. Both legs
  now pause in one step and their cancels are sent together.
- **A failed save on Pause or Resume leaves the legs exactly as they were.** It used to drop a leg's retry delay and
  "No balance" hold even though the pause or resume itself was undone, and a group failing part-way left earlier legs
  changed.
- **Remove waits until the bot has checked for orders left from its last run.** Right after a restart, removing the last
  leg on a token took that token out of the startup check, so an order the previous run left resting there was never
  found or cancelled. Remove now says the bot is still checking and changes nothing until it is Running. A leg whose
  token id isn't a valid Polymarket token can still be removed, since it can't hold an order.
- **Removing and starting a market on the same token at once no longer cuts off its prices.** A late "stop watching this
  token" from the Remove could arrive after the Start, leaving the new leg with no order book, so its order was never
  repriced, depth-checked or pulled. The feed now keeps a token subscribed while any leg farms it.
- **An order with too little depth ahead is cancelled at once when the best bid moves into it.** The bot used to move
  such an order lower whenever the new price had enough depth, without checking the order itself, and that move could
  be put off (heartbeat lost, a tick-size lookup failing, a re-peg backing off), leaving an order with less than your
  minimum of other people's bids ahead on the book. It is now cancelled straight away, and the bot quotes again as soon
  as Polymarket confirms the cancel. Activity shows "Order cancelled" then "Order placed" for this, not "Order replaced".
- **A placement decided a moment before a book update or an Edit is no longer sent when it no longer holds.** Right
  before the order goes out, the bot now re-checks the price, the depth ahead, your minimum depth and distance, and the
  two-sided rule against the current book and settings, and sends nothing if the decision changed. Before, a BUY could
  go out at the old price after the depth had gone or the book had moved onto it.
- **A new order is checked as soon as it lands.** While an order is on its way, the bot skips its depth and price
  checks; once it landed, it used to wait for the next book update or the 30 s timer. If the depth ahead went or the bid
  moved onto it in the meantime, the order could rest unprotected for up to 30 s on a quiet market. It is now checked
  straight away, and pulled or moved if it needs to be.
- **A placement stopped while its tick size was read no longer sends an order.** Before each order the bot reads the
  market's tick size. If during that read the leg was paused, edited or removed, the bot lost its heartbeat or feed or
  began shutting down, the leg expired, or another order on the same market came back unclear, the order was still
  sent, then cancelled again or left resting on the stopped leg. The bot now checks again right before sending, and
  sends nothing.
- **After the market feed reconnects, nothing is placed until the fresh order book arrives.** The bot allows placing
  again as soon as the feed reconnects, a moment before each market's fresh book comes in. A placement decided before
  the drop, or one already on its way when the feed dropped, could be sent in that gap at a price checked against the
  old book. It now sends nothing, and the leg quotes again from the fresh book as soon as it arrives.
- **Our own orders are counted at what was actually sent.** To keep our own bids from counting as protection, the bot
  subtracts them from the book. It used the leg's current size, so right after an Edit part of our own resting order
  could look like other people's money (and an Edit up could hold a protected placement back), and share rounding
  could hold back a placement with exactly enough depth. It now uses the price times the shares actually sent.
- **A saved leg with a size or tick the dashboard would never accept loads paused.** A hand-edited `markets.json` could
  hold an order size above $1,000,000 or a tick size finer than 0.0001 (Polymarket's finest), values too large or too
  fine for the bot's arithmetic. Such a leg now loads paused with the reason; Edit can fix the size, and a leg with a
  bad tick has to be removed and added again.
- **A wallet file the bot can't check no longer counts as "no wallet".** If the data folder couldn't be read (for
  example, a permission problem), the bot treated the wallet as missing: it waited for a wallet instead of reporting the
  error, and Remove didn't wait for the startup check. It now reports the error, and Remove waits as it does with a
  wallet saved. A wallet that really isn't there is handled as before.
- **The Markets table no longer crashes on a paused leg with a size too large to count in shares.** Such a leg now
  shows its dollar size with no share count, as when the price is unknown, instead of breaking the page.
- **Start never gives a new leg an id another leg already has.** Leg ids are made from the time and random letters, and
  Start didn't check them, so in a rare clash two legs could share one id (one order status, and Remove, Pause or
  Resume acting on the wrong leg). A new leg whose id is taken now gets a fresh one.
- **Overview, Markets and a leg's Edit drawer no longer fail to load on absurd saved values.** A hand-edited
  `markets.json` with a distance, tick or auto-pause limit far out of range broke those pages. The value now shows as a
  dash (or an empty field in Edit) and the share estimate is left out.
- **Below 10¢ or above 90¢, a side no longer goes up next to one that can't.** Polymarket only rewards both sides
  together there, so a leg waits for the other side. It used to count the other side as ready when that side's market
  was waiting on an open-orders check, or when that side was being paused, expiring, auto-paused or pulled at the same
  moment; the first side then went up alone, and a side already up had its 30-second limit restarted. Now only a side
  that will actually stay up, or can actually place, counts.
- **Shutdown cancels resting orders at once and doesn't report a clean stop while an order may still land.** It used
  to wait only 5 seconds for an order placement still in progress (a placement may take 15), sweep, and report no
  orders left, so an order Polymarket accepted after that sweep stayed on the book. It now cancels the orders it knows
  about straight away, waits as long as a placement may take, cancels any order that landed meanwhile by its id, then
  sweeps; if a placement is still unanswered or came back unclear, it says so in Activity and asks you to check your
  open orders on Polymarket.
- **More out-of-range saved values now load a leg paused.** Besides the size and tick fixed earlier, a hand-edited
  distance over 50¢, minimum depth over $100,000,000, auto-pause limit that isn't above 0 or is over 100¢, auto-pause
  starting bid outside the price range, or tick coarser than 0.1 used to load the leg active. Such a leg now loads paused
  with the reason; Edit fixes the distance, depth or limit, changing or turning off the limit fixes a bad starting bid,
  and a bad tick needs the market removed and added again.
- **After the market feed reconnects, a side no longer goes up alone below 10¢ or above 90¢.** If one outcome's order
  book came back before the other's, the bot counted the other side's order (being placed, or resting) as up and
  placed this side, while the other side's own order was then refused for having no book. A side without its book now
  doesn't count until the book is in.
- **A market stays blocked until its orders are checked, even when an older check finishes first.** After a placement
  came back unclear, the bot blocks that market until an open-orders check settles it. A check that had started just
  before (so it couldn't see the new order) could finish empty and lift the block, letting another leg there place
  before the order was found. Only a check that began after the unclear placement lifts the block now.
- **A Resume or an extension is no longer undone by an auto-pause or expiry the bot had just decided.** If you resumed
  an auto-paused leg, or extended an expiring one, in the moment before the bot carried that decision out, it paused
  the leg again and saved that (so it stayed paused after a restart), or cancelled the leg's order or the one it placed
  since. The resumed or extended leg now keeps running with its order, and no false alert is sent; only a cancel the
  auto-pause had already started still finishes.
- **Losing the market feed or the heartbeat now takes every order down, including late ones.** An order sent just
  before the feed dropped or the heartbeat was lost, which reached Polymarket afterwards, stayed up with nothing
  checking it; it is now cancelled as soon as it lands. If the cancel after a disconnect got no answer at all, its
  orders stayed marked as live and nothing retried them while the feed was down; they are now retried every 30 seconds
  until Polymarket confirms them gone. A market whose book shows no bids at all now pulls an order that needs depth
  ahead of it, instead of leaving it up.
- **Shutdown's final cleanup no longer leaves an order behind when Polymarket is slow or its answers are unclear.** An
  order whose cancel at shutdown wasn't confirmed is cancelled again at once, and again together with whatever the
  market listings show the moment they are done, even when the listing doesn't show it yet. No cancel waits on
  another's answer, so a slow, failed or missing answer can't hold one back past the cleanup's 20 seconds. Markets
  removed or re-added during shutdown are still checked (markets farmed now first), and the cleanup ends as soon as
  everything it sent is confirmed gone.
- **Overview's "Resting in orders" keeps counting a bid until its cancel is confirmed.** While Polymarket hadn't yet
  confirmed a cancel (after a Pause, a depth pull, or a feed or heartbeat loss), the card showed $0 and 0 bids though
  the order could still be on the book. It now counts that bid at the amount it was sent for, and the line under it
  says how many bids are being cancelled.
- **A placement called off while its order is on its way no longer lets a second order go out beside it.** After a
  Pause, Remove, Edit, expiry, auto-pause or a reconnect while a BUY was still on its way to Polymarket, the leg was
  freed at once and could place again. Now it waits until Polymarket answers: the order that lands is tracked and
  cancelled until Polymarket confirms it, and the other side of a two-sided market doesn't go up on its strength.
  Removing a leg whose order is on its way keeps it, paused and saved; remove it again a moment later.
- **An Edit of size or distance can no longer let the order with the old values go out after the new ones are
  saved.**
- **A leg whose order filled or was cancelled on Polymarket is paused instead of looking live.** Before, the bot kept
  such a leg marked "live" on an order that no longer existed: the dashboard showed it resting, it counted as your own
  depth, and in markets under 10¢ or over 90¢ the other side kept counting it as up and could rest alone. The 30-second
  order check now asks Polymarket about any order its listing no longer shows. Once Polymarket confirms it gone, the leg
  is paused (and saved) and you get an "Order gone" alert: filled, or cancelled outside Polyfarmer; a fill shows in
  Positions. Resume the leg from Markets when you're ready. An order that just hasn't appeared in the listing yet is
  kept, and the bot's own cancels during a feed or heartbeat loss or shutdown never pause a leg.
- **Removing a market's last leg no longer drops an order check that is still pending.** After a placement there whose
  answer was unclear, the bot checks the market's open orders for an order it doesn't know about. Removing the market's
  last leg before that check ran took the market out of every check (also after a restart), so such an order could rest
  unwatched. Remove now cancels the leg's own order as usual and keeps the leg, paused, until the check is done; remove
  it again a moment later.
- **A fill the bot first learns of from its own cancel now pauses the leg too.** Polymarket answers a cancel of a
  filled order "order already matched"; the bot read that as a plain cancel and bought again. Now a re-peg, a depth
  pull, an expiry or pause, an order called off as it lands, a cancel retry, an orphan's cancel, or the order check
  that finds an order filled pauses the leg (saved) with an "Order filled" alert, and nothing more is bought until you
  resume it. Each fill is reported once.
- **A fill the bot learns of from one of its cancel-alls also pauses the leg.** When the market feed dropped, the
  heartbeat to Polymarket was lost, or the bot shut down, a filled order in that cancel's answer read as cancelled: the
  leg quoted again once the feed or heartbeat was back, or on the next start. Now its leg is paused (saved) with an
  "Order filled" alert, like a fill seen by a single cancel.
- **A dashboard Edit, Pause or Remove that finds the order already filled says so.** When their cancel found the leg's
  order filled, the dashboard read it as a plain cancel: an edited leg bought again with its new values, and Pause and
  Remove said nothing. Now you get an "Order filled" alert; an edited leg is paused (saved, new values kept) and a
  removed leg is still removed. If a fill's pause can't be saved, it is saved the next time that fill is seen, unless
  you resumed the leg meanwhile.
- **A market's "Your bid" box opens empty.** It was filled with a suggested price, so the order book marked a
  "YOUR BID" level before you picked one, right next to your real order. The suggestion now shows as a grey hint in
  the box, and the book marks your bid only once you type a price or click a bid. Switching Yes/No clears it too, Start
  asks you to pick a bid, and shares you type before picking one keep their count.
- **The order book shows your orders more clearly.** Your bid's row is highlighted across the whole row and its tag
  says how much of other traders' money is ahead of it ("YOU · $59 ahead"; your own orders don't count). When you farm
  the other outcome too, its order shows where it rests on this book's asks ("YOUR YES @ 89.4¢", in the right bucket
  when prices are grouped).
- **Know at once when an order fills.** Polyfarmer now listens to Polymarket's private feed of your own trades. Every
  fill of your orders, even a partial one, pauses its leg at once (saved), sends one "Order filled" alert, and cancels
  whatever is left of the order. A later fill of the same order, even after you resumed the leg, pauses it again
  ("filled again"). If a trade then fails on Polymarket you are told; the leg stays paused. Before, a fill was noticed
  only when a cancel or the 30-second order check ran into it, and a partly filled order whose rest was then cancelled
  looked like a plain cancel, so the leg could buy again. After a reconnect, recent orders are checked, so a fill missed
  while the feed was down still pauses its leg. Your Polymarket API credentials are sent only to Polymarket's private
  feed, over an encrypted connection, and never logged.
- **Dependency check passes again (serde).** serde, serde_core and serde_derive 1.0.229 were yanked from crates.io,
  so cargo-deny refused them. The lockfile goes back to 1.0.228 (September 2025). 1.0.230 is younger than the
  7-day minimum until 2026-12-15. No code changes.

### Security

- **serde_json updated to 1.0.157** for RUSTSEC-2026-0649 (a `RawValue` built from a map skipped validation) and
  RUSTSEC-2026-0650 (a stack overflow when parsing a `Value` that contains the `RawValue` token). The version is
  taken before the usual 7-day wait as a security exception.

## [0.1.1] - 2026-11-27

### Added

- On a market's page, **Trades** and **Top holders** can be minimized to their title bar (the chevron next to the
  title). The choice is remembered across markets and reloads, and a minimized panel loads nothing until it is
  opened again.
- The market page's price chart shows the price and time under the pointer: a line, a dot on the price and a
  label in your local time (dates only on "All"). It also works with the keyboard: focus the chart and use ← →,
  Home and End.
- A market's page shows, below the order book, the market's **Trades** and **Top holders** from Polymarket's
  public data. Trades lists the last 10 of at least $100, $1k, $10k or $100k (buttons; either side), fetched only
  when the page opens or a button is clicked. Top holders shows the 10 biggest holders of each outcome in one
  request, with shares and their value at the current mid, each linking to the trader's Polymarket profile.
  Read-only: nothing here changes what the bot trades.
- **Defaults for new markets**: Settings has a panel to set the size and safeguards (Depth ahead, Auto-pause,
  Expires) the new-order form starts with, and the form has a **Save as my defaults** button that saves what's in
  it. Saved to `defaults.json` in the data directory; markets you already farm keep their own settings. A missing
  or unusable file falls back to the built-in values ($100, $500, 5¢, 7 days), and **Reset to built-in** removes it.
- A project website at [polyfarmer.xyz](https://polyfarmer.xyz), in `site/`: what Polyfarmer does, a simulated
  live dashboard, an interactive look at Polymarket's reward scoring, install steps and an FAQ. Static files only,
  no third-party scripts or tracking, and every animation turns off for people who prefer reduced motion.
- "Stop quoting after" has a **Custom…** option, on the new-order form and in the edit drawer: type a whole number
  of hours or days, from 1 hour to 1 year (for example 12 hours before a game starts).
- A market's page can pause, resume and remove the legs you farm there: its "You're farming this" panel has the
  same statuses and buttons as the Markets table (Pause / Resume, Edit, Remove with a confirmation, Pause both /
  Resume both), refreshes every 5 seconds and right after any change, and shows even while the bot isn't trading.
  An expired leg says **Expired** (it used to read "waiting for conditions") and has an **Extend** button that opens
  Edit on its expiry. The order form warns when starting would add a second leg on an outcome you already farm.
- The order book on a market's page marks the price in the order form: clicking a bid level, typing a price or
  loading the page outlines that level with a **YOUR BID** tag, or draws a marker line where your bid would sit when
  nobody is bidding that price yet. It follows the book as it updates and the price grouping you pick.

### Changed

- Plainer wording for what a market pays: the market page says "Rewards on · **$314** a day" (was "pool $314/day"),
  and Find markets, the market picker and the Rewards page call the column **Daily rewards** (was "Daily pool",
  "Reward pool", "Pool"), in whole dollars with thousands separators ($1,905). "Your share of today's pool" now
  reads "Your share of today's rewards".
- The Rewards page's **LP rank** card is now **Rewards rank** ("of N wallets"): PolyRewards ranks every wallet that
  has earned liquidity rewards by rewards earned, which isn't the same as a ranking of liquidity providers.
- Shorter, consistent names for the order safeguards, the same in the forms, the Markets table, alerts, the README and
  the website: **Safeguards** (was "Safety & expiry"), **Depth ahead** (was "Min depth ahead" / "Min depth" /
  "Minimum depth"), **Auto-pause** (was "Auto-pause if best bid moves" / "volatility limit") and **Expires** (was
  "Stop quoting after"). Their help text now says exactly what each does: depth counts the bids above yours up to and
  including the best bid, auto-pause triggers either way and restarts on resume, and an expired leg can be extended.
  The Markets table's auto-pause tag shows the two prices that would trigger it, and the edit drawer's labels
  match the new-order form ("Size", "Distance").

### Fixed

- **The bot now reacts to a full order book from Polymarket straight away.** After a trade Polymarket can resend
  the whole book instead of a price change; the bot updated its copy but only re-checked its orders on the next
  price change or the 30-second check, so an order whose bids ahead had just been eaten (or a leg past its
  auto-pause limit) stayed exposed meanwhile. It also starts quoting as soon as the books arrive after connecting.
- **Several dashboard tabs open no longer make pages and buttons hang.** Each open page kept one or two live-update
  connections, and over plain http a browser allows only 6 per server, so three market tabs used them all. A
  background tab now closes its live updates and reopens them, with a refresh, when you come back to it. Alerts
  sent while it was in the background then show up in its feeds and on the bell, once each. If some may be missing
  (very many arrived, or the alert log was rotated meanwhile), the page says so and links to Activity.
- **Security: many wrong passwords sent at once no longer get around the login lockout.** Each guess is now
  counted before the password is checked, so a burst gets no more tries than the same guesses one at a time. This
  also applies to the setup code and to the current password when changing it. Only 4 password checks run at once.
  Any others get "Too many attempts" until one finishes.
- **Resuming a leg while it is being removed can no longer leave an untracked order on Polymarket.** Remove now
  holds the leg's order as cancelling, so nothing new is placed until the cancel is confirmed, and deletes the leg
  only if it is still paused with no order. Otherwise it is kept, with a message to remove it again.
- **Start farming refuses a price more than 50¢ below the best bid**, with the same "Distance must be between 0
  and 50 cents." message as Edit, and creates nothing. Before, Start accepted it (for example 1¢ under a 55.7¢ best
  bid) and the leg could then not be saved in Edit.
- **When your session ends (logout in another tab, a restart, the idle timeout), the whole page now goes to the
  login page.** Before, the next refresh of a live panel put a "Sign in" card inside the status strip and the
  panels (also the order book on a market's page and the Alerts window) while the rest of the old page stayed on
  screen. First run goes to the welcome page the same way.
- **Logging out now always ends the session.** If another page or panel of the same session was still loading
  when you logged out, it saved the session again as it finished and the old login cookie worked again. Logging
  out now sticks; a request still running finishes normally but can no longer restore the session.
- **A market leg with an invalid value in `markets.json` (for example a distance of 0) is no longer dropped at
  startup.** It vanished from the dashboard, the next save deleted it and any order it had resting was no longer
  tracked. It now loads paused with an Activity alert saying what's wrong; Resume refuses until Edit fixes it.
- **Dashboard preview: `cargo run --example serve` now listens on `127.0.0.1:8081` by default**, not the bot's
  port 8080, so it can run next to a bot on the same machine (`DASHBOARD_BIND` still overrides it). Its first-run
  welcome link now shows the address it actually listens on instead of always `127.0.0.1:8080`.
- **Dashboard preview: `cargo run --example serve` no longer opens the bot's `data/` folder.** Without `DEMO=1`
  it used the real bot's wallet, password and markets.json, so a market paused, edited or removed in the preview
  changed the real bot's file. It now uses its own `data-preview/` folder; `DEMO=1` still uses `data-demo/`.
- **Dashboard: a save no longer overwrites a newer one in markets.json.** A pause, resume, edit, remove or new
  market saved from the dashboard could land just after an auto-pause (or another change) and write it out of the
  file, so after a restart an auto-paused leg quoted again or a removed leg came back. Every save now happens in
  turn with the engine's own.
- **Engine: "No balance" always pauses on the second refusal.** The second "not enough balance" only paused the leg
  if it came within two minutes of the first. When the retry was held back longer (thin depth, the two-sided
  rule), it counted as a first refusal again and the leg kept retrying without ever showing "No balance". Now the
  leg pauses whenever its next attempt is refused for funds again; any other outcome in between starts over.
- **Engine: a re-peg can't undo another cancel, and doesn't hammer Polymarket.** Moving an order first marked it as
  being cancelled, then checked the market's tick size; if that check failed it "restored" the leg, which could
  wipe out a cancel another part of the bot had started (the order stayed up while the leg could place a second
  one). The tick is now checked before anything is touched. A failed tick read also used to be retried on every
  order-book update; now the leg waits 10 seconds, and only one re-peg per leg runs at a time.
- **Engine: no order on a leg you've just paused.** A decision to place made a moment before you paused (or before
  the leg expired, hit "No balance" or was removed) could still go out, leaving an order on a stopped leg until the
  next check pulled it. Placing now re-checks the leg itself at that moment.
- **Engine: a Deposit Wallet's orders are never signed the wrong way.** At start the bot asks Polygon whether your
  Polymarket wallet is a Deposit Wallet, which decides how orders are signed. If the public Polygon endpoint failed
  at that moment, it quietly assumed "no", and a Deposit Wallet then had every order rejected for the whole
  session. Now each endpoint is tried in turn, and if none can answer, the engine start fails with a clear message
  and retries shortly instead of guessing. (A wallet that answers "not supported" is a definite no.)
- **Engine: calls to Polymarket can no longer hang forever, and stray orders are cleaned up.** The Polymarket
  library sets no time limit, so a stalled connection could freeze the heartbeat watchdog, leave a leg "placing"
  for good, or block a shutdown or Remove. Every call now has a limit (5 to 30 seconds); a timeout counts as an
  outage. A placement that times out or hits a network error may still have gone through, so the bot now checks
  that market's open orders before placing there again. Every 30 seconds it also checks each market it farms and
  **cancels any open order no leg is tracking** (from a placement that timed out, a failed cancel, or one placed by
  hand on that market), with an alert.
- **Engine: shutdown leaves no orders behind.** Stopping the bot cancelled the orders it was tracking at that
  moment, but an order still being placed could land just after and stay up once the bot had exited. A stop signal
  arriving while the bot was busy starting could also be missed, so it kept trading until the service killed it. Now
  the stop signal is caught from the moment the bot starts; on shutdown nothing new is placed, placements in flight
  get a few seconds to land, everything tracked is cancelled, and a final sweep cancels any open order left on the
  markets it farms. Each step has a time limit, so a stop finishes within the service's 60 seconds.
- **Engine: a frozen market feed is noticed.** A connection that stays open but stops delivering data left the bot
  quoting on a frozen order book indefinitely. Now, if nothing arrives for 30 seconds (Polymarket answers the
  bot's ping every 10 seconds), the bot drops the connection, cancels its orders as on any disconnect, and
  reconnects. Connecting has a 10-second limit, a server that keeps dropping the connection gets a growing delay
  instead of a tight reconnect loop, and connect/disconnect alerts are limited to one per 5 minutes while it flaps.
- **Engine: a leg is never deleted automatically any more.** Three failed placements in a row used to remove the
  leg from your markets for good, and network blips, timeouts and Polymarket being busy (5xx, rate limits) counted
  as failures, so a short outage could wipe every leg. Now outages only back off (2 seconds doubling to a minute)
  and never count, with one alert if they keep happening; three real rejections in a row **pause** the leg (saved)
  with an alert giving Polymarket's reason. Fix it in Edit and Resume.
- **Engine: an order Polymarket rejects is no longer treated as placed.** Polymarket can answer a placement with
  "success: false" and no order id. The bot took that as a placed order, so the leg showed Live on an order that
  didn't exist and then stayed stuck "cancelling" it. It's now a rejection with Polymarket's reason; a refusal for
  lack of funds sent this way gets the "No balance" handling too.
- **Engine: the startup safety check no longer skips a market it couldn't read.** At start, the bot lists and
  cancels any open orders on the markets it farms. If listing one market failed, it was only logged and the bot
  started anyway, trading beside that market's old orders. Now that counts as a failed check: what was found is
  still cancelled, and the start is retried. Reading a market's orders also stops after 50 pages instead of
  possibly looping forever.
- **Engine: a reconnect no longer forgets an order placed while it was cancelling.** After the market feed dropped,
  the bot cancelled its orders and then reset every leg, including one whose order landed during that cancel, so
  the order was forgotten and the leg could place a second one beside it. Now placement stops the moment the feed
  drops (its order books are cleared until it reconnects), and only the legs whose orders were in the cancel are
  reset. The heartbeat's cancel works the same way, and pauses placement before cancelling instead of after.
- **Engine: a re-peg's new order gets the same checks as any other.** Moving an order cancelled the old one and
  placed the new one straight away at "best bid − distance", skipping the "Depth ahead" check, Polymarket's
  two-sided rule, tick handling, retries and the "No balance" handling. Now, once the old order is confirmed gone,
  the leg goes through the normal placement path at once; if the depth ahead has gone, it waits instead of placing
  unprotected. Alerts still say "Order replaced".
- **Engine: an order can no longer end up resting on Polymarket untracked.**
  - A cancel (from the engine, or from Pause/Edit on the dashboard) now only claims the order the leg holds at that
    moment. Before, a re-peg that put up a new order in between could be overwritten, and the new order was left
    resting with nothing watching it.
  - A leg paused or expired while its order was being placed now cancels that order if it landed meanwhile, instead
    of marking the leg as having none.
  - Pause and a size/distance edit also settle an order that is still being placed.
- **Engine: a bulk cancel only frees the orders Polymarket confirms gone.** After a disconnect or a lost heartbeat,
  orders Polymarket did not confirm cancelled used to be treated as gone, so a second order could be placed beside
  them. They now stay "cancelling" and are retried every 30 seconds, with an alert; the startup check refuses to
  trade while any are still open, and shutdown reports them.
- **Engine: full order-book updates after trades are no longer ignored.** Polymarket resends a token's whole book
  as a single message (often after a trade). The engine only read the list form sent on subscribe, so its book,
  which the safeguards use, could be out of date. The engine and the market page now share one reader, and best
  bid/ask come from the price levels rather than their order in the message.
- **Depth ahead no longer counts your own orders.** When the best bid moved onto a resting order, the re-peg check
  added up the bids between the new price and the best bid, which included that order itself (and any other leg of
  yours on the same outcome). So an order could move with less of other people's money ahead of it than the "Depth
  ahead" you set. Every depth check in the engine now leaves your own resting orders out.
- **"Not enough balance" no longer retries silently forever.** Before, a leg Polymarket refused for lack of funds was
  retried on every order-book update with no alert. Now it retries once after 15 seconds (a fill that is still
  settling can lock funds for a moment), and if it is refused again within two minutes the leg is **paused** and the
  Markets table and the market page show **No balance**, with one alert saying how much the order needed. Add funds or
  lower the size, then Resume. The same applies when a re-peg's new order is refused. It never counts as a failed
  placement, so it can't auto-remove the leg.
- Order form and preview fixes:
  - In **Both sides** mode the shares box showed the whole size at this side's price. It now shows this side's
    shares (half the size), labelled with the outcome ("39 No shares"), and typing shares sets the total to match.
  - Share counts are rounded the way orders are placed (to 2 decimals) in the meter and the preview, which used to
    show unrounded or whole numbers. A size just under the reward minimum (49.6 vs 50) no longer looks like it
    meets it.
  - Starting **Both sides** when the other outcome's best bid is too low to bid the same distance below it is
    refused with a clear message, instead of creating a leg that waits forever. The preview and meter say "no
    room below its best bid".
  - "Order replaced" alerts show the size the new order was placed with, not the one from before an edit.
- Links to polyfarmer.xyz now show a preview card on X, Discord and other apps: the site announced a large image
  card but never said which image, so none appeared. It now has a 1200×630 preview image and the matching tags.
- The Rewards page's rank card retries a failed lookup after 5 minutes instead of showing "rank unavailable" for
  an hour, and a failed check no longer blanks a rank it already found: it keeps showing it with "last check failed,
  retrying". While the first lookup runs it says it can take a minute.
- The Rewards page's rank card no longer says "rank unavailable": PolyRewards' leaderboard has grown to ~27 MB and
  took over two minutes to download, past the 90-second limit. It is now fetched gzipped (~6.5 MB, a few seconds),
  unpacked with a size cap, with a 3-minute limit.
- The new-order form's size accepts cents. Typing a share count fills in shares × price (108 × 21.9¢ = $23.65),
  which the box used to refuse on **Start farming** because it only took whole dollars. Saved defaults take whole
  cents too.
- Auto-pause: resuming a leg it had paused didn't restart the limit, so if the price hadn't come all the way back the
  leg sat on "Waiting" with no order and no message. Resume now restarts the limit from the current best bid (as
  changing the limit in Edit already did), after an auto-pause or a pause of your own; "Resume both" resumes both
  legs or, if a price can't be read, neither. A leg with no order yet whose best bid moves past its limit now pauses and
  says so, instead of waiting silently, and an auto-pause raises one alert even when the timer and the price feed
  see the move at the same moment.
- Accessibility (Lighthouse 100 on every dashboard page): the payout charts, Find markets' sort menus and the
  market page's size boxes have names for screen readers, the hover tooltip stays out of the accessibility tree
  until it shows, KPI links are underlined rather than told apart by colour alone, and Overview no longer jumps as
  its panels load. The browser console no longer warns about an unrecognised `bluetooth` permission on every page.
- The market page's order book drew each depth bar from that level's own size, while the Total column next to it is a
  running total, so a row could show a small bar beside a big total. Bars now draw the running total, growing away from
  the spread, on one scale for bids and asks (the deeper side is the full width), as on polyfarmer.xyz.
- Dashboard layout: at 1280px the Markets table cut off Expires and the Pause/Edit/Remove buttons, Browse titles ran
  over the numbers next to them, and Overview cut Score to "SCO". Tables now fit, the row buttons stay pinned in
  reach on narrower screens, the app works from 1024px wide, and sticky table headers no longer slide under the
  status bar.
- The 5-second Markets refresh no longer drops keyboard focus or a table's sideways scroll. The edit drawer and the
  Remove dialog keep Tab inside, return focus where it came from, and the closed drawer can't be reached by Tab
  (its shadow no longer shows along the right edge). Remove's dialog focuses Cancel and names the action. Toasts
  moved to the bottom right, clear of the page's buttons.
- Faint text, the blue and red buttons and the light theme's green, amber and blue now read at 4.5:1 or better.
- Money is shown one way: dollars and cents everywhere on Rewards ("<$0.01" for dust, the exact amount on hover),
  the same style for Size and Min depth, "<$1" instead of "$0" for tiny book levels, and amounts are rounded rather
  than cut off.
- The order preview no longer shows negative distances ("−74¢ below best bid"); the score box says roughly what size
  reaches the reward minimum. Starting a market shows "Added to your markets". Activity keeps the time of day for
  older entries and says when a filter matches nothing. The link-error page has a paste box. One name, "Find
  markets", for the market finder; Rewards uses the Markets page's status words; every status explains itself on
  hover; Browse says "ended" for markets past their end date; big event pickers tuck away markets without rewards.
- A cancel that failed (for example a network error) could still free the leg: pausing, expiry and auto-pause
  marked it "waiting" whatever the cancel's result, and any cancel left unconfirmed for 30 seconds was reset the same
  way. The old order could then keep resting on Polymarket while the leg showed as paused, or next to a new one.
  A leg is now freed only once Polymarket confirms its old order is gone. Until then the bot retries about every
  30 seconds, places nothing new for that leg, and alerts you after three failed tries (not during an outage the
  heartbeat already reported). "Gone" now means a real "not found" or a cancelled or matched order: a timeout or
  server error while checking no longer counts, and neither do two unclear cancel replies in a row.
- A replace that was in progress when its market was paused, expired or auto-paused could still place the new order.
  It now stops and places nothing. An order a replace had to discard is now cancelled with confirmation, with an
  alert if Polymarket doesn't confirm it.
- While a leg was cancelling, a paused, expired or volatile market re-sent its "Paused" alert and another cancel on
  every book update. It now waits for the cancel in progress (a volatility trip still pauses the leg, once).
- On a market priced at or below your distance (for example a 1¢ best bid with a 2¢ distance), the bot sent a cancel
  for an order that didn't exist on every book update, with a false "Order cancelled" alert. It now just waits.
- The volatility auto-pause saved `markets.json` outside the state lock, so a save racing with it (such as removing
  a market) could bring a removed market back after a restart. It now saves under the lock, and a failed save is
  reported as an alert.
- When the edit drawer rejected a value, it reopened with the saved settings and you had to retype everything. It now
  keeps what you typed.
- Pasting a sports or esports link (for example `polymarket.com/esports/league-of-legends/worlds/<match>` or
  `polymarket.com/sports/nba/<game>`) failed with "Not a Polymarket market URL". Every polymarket.com link now
  works: game and event pages, `/event/<event>/<market>`, `/market/<market>`, language prefixes such as `/es/`, and a
  bare slug. Links to other sites, and slugs with anything other than letters, digits, `-` and `_`, are refused.
- A page with several markets (a game's winner, handicaps, totals, props…) now opens the picker instead of jumping
  to the market that shares the page's slug. Markets that pay rewards come first, the main market on top, with
  each market's daily pool; markets without rewards are dimmed at the bottom.
- "Rewards on" was shown for markets with no reward pool: Polymarket gives most markets a min size and zone
  (often 50 shares and 4.5¢) whether or not anything is paid. A market now counts as rewarded only while a reward
  program is paying, and its daily pool is shown on the market page.
- When Polymarket changed a market's tick size while Polyfarmer was running (for example from 1¢ to 0.1¢), orders
  failed with "Price … has 3 decimal places" and the market was auto-removed within milliseconds. Polyfarmer now
  follows tick-size changes live, re-reads the tick from Polymarket when its order library disagrees with the
  market, and never counts a tick change as a failure.
- After a failed order, Polyfarmer waits before trying again (2 s, then 4 s, up to a minute) instead of retrying on
  the next book update, so the three failures that auto-remove a market can no longer happen in a single burst.
  Resuming a market clears the wait. Orders that fail only because collateral is still settling are retried as before.
- Saving `markets.json` from two places at once could leave a broken file that stopped Polyfarmer from starting.
  Each save now writes its own temporary file.
- Removing a market often needed several clicks: the Markets table refreshes every few seconds, and a refresh while
  the confirm dialog was open replaced the button, so Confirm silently did nothing. Refreshes now wait while the
  dialog is open.
- The Score on Markets and Overview ignored Polymarket's two-sided rule, so after pausing or removing one side the
  other kept showing its two-sided score. It now shows what Polymarket scores: the weaker side when both are live,
  a third for one side alone (midpoint 10-90¢), or nothing outside that range. Hover a score for the breakdown.
- Polymarket's "scoring" check marks could stay stale for up to 15 seconds after an order changed.
- On Windows, closing the console window (or logging off, or shutting down) killed Polyfarmer without
  cancelling its resting orders. It now cancels them first, as Ctrl+C does.
- Error messages on the Markets page vanished within a second, because the table's next refresh redrew it. They now
  also appear as a toast that stays until you close it.

### Changed

- The market page's order book no longer marks the price you're about to bid with "NEW". It only appeared when
  someone else already bid at that exact price and it pushed that row's price out of line. Clicking a bid still
  sets your price, and the order panel still shows where your bid sits.
- The shortest expiry is now 1 hour (it was 1 minute, which the forms never offered). Anything shorter is refused
  with a clear message.
- Updated `tokio-tungstenite` (the WebSocket client for Polymarket's live feeds) from 0.24 to 0.30: faster message
  reading, and one fewer duplicate dependency.
- Updated `rand` from 0.8 to 0.10. Keys, salts and nonces still come straight from the operating system's random
  source; if it ever fails, Polyfarmer now reports an error instead of crashing.
- Updated `chacha20poly1305` (wallet encryption) from 0.10 to 0.11. Wallets saved by earlier versions open
  unchanged, and wallets saved now still open in earlier versions; tests pin both.
- Updated `argon2` (password hashing) from 0.5 to 0.6, with the same settings. Existing passwords keep working,
  and passwords set now still work in earlier versions; tests pin both.
- Removing a market now cancels its order first and only removes it once the cancel is confirmed. If the cancel
  fails, the market stays, paused, so its order is still tracked instead of being left on Polymarket unwatched.
- Polymarket only rewards both sides together while a market's midpoint is under 10¢ or over 90¢, so a bid on one
  side alone there earns nothing but can still be filled. In that range the bot now quotes a market's two sides
  together: a side waits until the other can go up too, and a side left alone (the other paused, expired, short of
  depth or failing to place) is pulled after 30 seconds, then waits a little longer each time (30 s up to 10 min)
  so a failing side can't cause a place-and-cancel loop. A market farmed on one side only stays off the book in
  that range. Markets shows why a side is waiting ("Waiting" with the reason, or "Needs both sides"), and Activity
  notes each pull. Between 10¢ and 90¢, where one side alone still earns a third, nothing changes.

- The install steps use the latest release (`git clone --branch v0.1.0`) instead of `main`, and the README
  explains how to update to a new version. CONTRIBUTING describes the release steps.

## [0.1.0] - 2026-10-29

The first public beta.

### Added

- **Trading engine** for Polymarket's V2 CLOB: keeps a resting BUY a set distance below the best bid,
  re-pegs it as the book moves, and cancels it when your minimum depth, volatility limit or expiry
  says so. Cancels every resting order on shutdown, WebSocket loss or heartbeat failure.
- **Dashboard** (axum + Askama + htmx, embedded in the binary), a dark trading-terminal style:
  Overview, Markets (pause, resume, edit in place, remove), Market view with a live order book
  that includes cumulative USD depth, a reward-weight meter and a price chart, Positions, Rewards
  (daily history and all-time), a live Activity feed, and Settings.
- **Reward scoring** that follows Polymarket's rules, including the one-sided penalty and the
  two-sided requirement outside the 10-90 cent range.
- **Wallet setup** with on-chain detection of your Polymarket wallet, support for deposit wallets,
  and a balance read straight from the chain.
- **Remote access**: a one-time setup code for first run (replaces the old loopback-only check),
  `DASHBOARD_SECURE_COOKIES` for HTTPS, a startup warning when the dashboard is reachable from the
  network, and documentation for Tailscale Serve and SSH tunnels.
- **systemd unit** (`deploy/polyfarmer.service`) with a hardened sandbox, and SIGTERM handling so a
  service stop cancels resting orders before the process exits.
- **Dependency policy**: `deny.toml` (cargo-deny) and `.cargo/audit.toml` (cargo-audit); every accepted
  advisory has a written reason and review date.
- `.env.example` as the one documented list of settings, with a test that keeps it in step with the code.
- `SECURITY.md`, `CONTRIBUTING.md` and this changelog.
- When the engine can't start, the terminal, the dashboard and the activity feed now say it is usually a network,
  VPN or regional-block problem, and the terminal logs the full error.
- A fuller README: install steps for Linux, macOS and Windows, a first-run guide, screenshots, an FAQ and
  the known limits. Also issue forms (bug, feature, question), a pull request template and
  `THIRD_PARTY_NOTICES.md` with the htmx and Geist font licenses.
- CI also builds, lints and tests on Windows and macOS, not only Linux.
- Simpler Windows install steps: three `winget` commands and a Git clone, with no downloads from the project page,
  no NASM and no environment variable to set. CI now checks the Windows build with NASM removed.
- Shorter, beginner-friendly macOS install steps that also cover Macs with Rust already installed (for example
  through Homebrew).
- A logo: a blue stem with a green leaf. The dashboard shows it in the sidebar, and browser tabs have a favicon
  and touch icon for the first time. Ready-made variants (transparent, dark blue, black) are in `docs/brand`.
- Your rank among Polymarket liquidity providers on the Rewards page, with a "Top 1%"-style tier, from the public
  leaderboard files of PolyRewards (a community site). Your wallet is looked up locally; its address is never sent.

### Changed

- The name is written "Polyfarmer" in the dashboard and documentation; the program, crate and commands
  stay lowercase (`polyfarmer`).
- `tests/chaos_monkey.mjs` refuses to run unless `CHAOS_TARGET_IS_DEMO=yes` is set, because it clicks at
  random and could act on a live instance.
- The Code of Conduct names a contact address for reports.
- A clearer Rewards page. The top row shows today so far, yesterday, the last 7 days, all time and your LP rank.
  "Today, by market" lists only the markets you farm (with their status) plus any market that paid today. The daily
  chart and table are one "Daily payouts" panel. The Overview rewards panel loads in the background.
- Overview: "Rewards today" moved next to "Resting in orders" and shows yesterday's payout underneath; the rewards
  panel adds a Yesterday row.
- Reward times on the Rewards page are shown in your own time zone (12-hour) with UTC in brackets, e.g.
  "since 7:00 AM (00:00 UTC)". Without JavaScript they stay in UTC.
- Reward history now comes from your actual payouts in Polymarket's activity feed, so it starts from your first
  payout ever, not from the day Polyfarmer was installed, and can't miss or misrecord a day.
- The demo (`examples/serve`) can run on another port with `DASHBOARD_BIND`, and shows sample reward data.

### Security

- Wallet key encrypted at rest (ChaCha20-Poly1305); key material is wiped from memory after use.
  Secret files and the data directory are created owner-only from the start and written atomically.
- Admin password stored as an argon2 hash, hashed off the async runtime; new passwords must be
  12-128 characters.
- Login and setup-code throttling per source with escalating lockouts, plus a global ceiling.
- Sessions are server-side, bounded in number, self-cleaning, expire after 12 hours idle or 7 days in
  total, and are all invalidated when the password changes. The cookie is `HttpOnly`, `SameSite=Lax`,
  and `Secure` with the `__Host-` prefix over HTTPS.
- CSRF tokens on every state-changing request, cross-site requests refused, request bodies capped at
  64 KB.
- Strict Content-Security-Policy (no inline scripts, no `eval`) and the standard hardening headers; HSTS
  over HTTPS; pages are never cached.
- Every form value is range-checked; a handler panic is contained and returns a generic error.
- The process disables core dumps and ptrace; the systemd unit drops all capabilities and restricts
  syscalls and address families.
- Updated rustls, rustls-webpki, webpki-root-certs and tokio to the first fixed releases for advisories published
  in October 2026 (TLS secrets in `Debug` output, a key-exchange downgrade, distrusted emSign intermediates, an
  `AsyncFd` unsoundness), found by the weekly dependency check.
- Updated dependencies to clear three reachable advisories and a yanked crate, and updated the vendored
  htmx to 2.0.10.

### Fixed

- Today's reward total on Overview and Rewards now shows while you farm: it is the sum of the per-market amounts,
  so it always matches the rows (Polymarket's day-total figure lags during the day). The three places that show
  today's rewards now share one cached request.
- Today's rewards now include markets you have paused or stopped farming since they paid. Before, those dropped out of
  the per-market list and the total once their live share fell to 0%.
- "Today, by market" no longer lists hundreds of markets you don't farm.
- The Linux install steps include `cmake`, which the build needs on newer distributions such as Ubuntu 26.04.
- Unbounded memory growth: a string leaked on every WebSocket error, caches that never evicted, and a
  refresh task that could stay stuck after a panic. Reading the activity log no longer loads the whole
  file.
- Login lockout that never triggered.
- The "Start farming" button being replaced by the placement preview, filter selects not keeping their
  value, an empty one-week price chart, and the balance showing 0 when it was read from the wrong wallet.

### Removed

- Three old command-line smoke-test binaries, five unused engine helpers, and a redirect for a URL
  from an unreleased earlier UI.
- The one-off script and data used to create the Hacktoberfest issues (`issues.json`,
  `scripts/seed_hacktoberfest_issues.py`). They stay in Git history.
- The daily reward snapshot file (`data/reward_history.json`) and its `REWARD_HISTORY_FILE` setting; history comes
  from Polymarket's payout records instead. An existing file is simply no longer read.

[Unreleased]: https://github.com/Vayz0001/polyfarmer/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/Vayz0001/polyfarmer/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Vayz0001/polyfarmer/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/Vayz0001/polyfarmer/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/Vayz0001/polyfarmer/releases/tag/v0.1.0
