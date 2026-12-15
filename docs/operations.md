# Running a network: updates, metrics and the admin UI

A coordinator does more than share friends. It keeps every server in its network on the latest signed release, and gathers what each server sees into an admin web UI: players and where they are, what's being played, pings, load and bandwidth.

## Automatic updates

### How a release reaches the servers

1. **The coordinator finds it.**
   - It asks GitHub for the latest release every 10 minutes.
   - It only takes a release whose `SHA256SUMS` carries the release key's signature for that release's version (its tag), and which has a server build.
   - An unsigned release is never rolled out.
2. **It waits for update windows.** A release is installed on a server only during an [update window](#maintenance-windows) booked for that server or for the whole network, so its players know days ahead when it restarts. Until one is under way, the rollout waits ("waiting for an update window"). Within a window, a server updates at once, players on or not: they were told when.
3. **One server goes first (the canary).**
   - The coordinator picks the quietest server that installs updates and is in an update window, and its next heartbeat answer names the release.
   - The canary must run the release and keep reporting in for 10 minutes.
   - If it doesn't come back, or its updater rolls back, the rollout halts there.
   - If its window ends before it installed the release, the next window picks again.
4. **The rest follow,** each in its update window (a whole network's window covers every server). A window should be long enough for the canary's 10 minutes and the rest: an hour is plenty.
5. **The coordinator updates itself** once the canary has proved the release, in an update window for the whole network (its machine's updater installs every program there, the game server's too), when the installer's updater is on its machine. If that updater fails or rolls back, the coordinator doesn't ask for that release again for 6 hours (it reads `update-status.json`), so a bad release doesn't restart its machine every 30 seconds.

**Without a window:** **Update now, without a window** (Updates) lets a rollout go out at once, for an urgent fix: then each server updates when it has no players on, or two hours into the stage whatever, and players get no warning ahead. **Roll back** always goes out at once. A new release waits for windows again.

**What's rolled out on its own:** a release newer than the one being rolled out (with none yet, not older than the coordinator's own), and at most one major version past it. Anything else is recorded, and an admin can roll it out (Roll this out). The signature names the version, so an old signed release published again under a new tag doesn't verify.

### What players see

While a release is going out, `/v1/servers` carries the rollout (see the [coordinator's API](friends.md#the-coordinators-api)), and players' launchers show a notice under the launch bar, read again every minute:

- **Before:** the update window, as a maintenance notice ("Server update today, 8:00 pm NZDT"): see [Maintenance windows](#maintenance-windows). The rollout itself is only in the directory while an update window is under way (or it goes out without one).
- **While it's tested:** the canary's minutes left, and when the player's own server updates: about two minutes after the test (without a window, for a server with players on, once they leave and by two hours into the stage at the latest). They can keep playing until their server restarts.
- **While their server restarts:** back in about two minutes (the launcher checks every 15 seconds), and a server already on the release to play on meanwhile.
- **When their server runs a newer release than their launcher** (it turns older games away): **Update and restart**, and **Play** waits.

Each server is shown with its version (old → new while it installs) and what's happening to it. Times are relative first, then the clock time in the player's own time zone and 12 or 24-hour style ("in ~16 min, about 9:46 pm NZDT"); the coordinator sends Unix timestamps only.

### On each machine

The server and the coordinator run unprivileged, and can't change their own programs. The installer adds a root updater:

- `/opt/5th-echelon/update.sh`;
- `5th-echelon-update.path`, a systemd unit that starts it when a request appears.

**When a server is told to update:**

1. The server writes the version to `update-request` in its folder.
2. The updater reads the start of that file (never through a link, a pipe or a folder, which it just removes) and checks it's a release number. It does nothing while the installed release isn't known (a `--binary` install whose version it couldn't read), and doesn't try a version that just failed again for an hour.
3. It downloads that release from GitHub, and checks `SHA256SUMS` against the release key (the signature must name that version) and the binaries against `SHA256SUMS`.
4. It keeps the running binaries in `/opt/5th-echelon/previous/`, swaps in the new ones and restarts the services.
5. It waits up to 90 seconds for the server (and coordinator) to answer with the new version. If they don't, the previous binaries go back.
6. It records the result in `/var/lib/5th-echelon-update/update-status.json` (root's; the server and coordinator only read it), which the server reports to the coordinator.

The updater runs as root in a sandbox: it can only write its program folder, its records and status, and the services' requests.

**Downgrades:**
- The updater never installs a release older than the one running, except the one it kept in `previous/`, which is how a rollback works, and only for 14 days after the update.
- It never goes below `/etc/5th-echelon/min-release` (root's): the release the installer last installed, raised to the one each update replaced.
- The installer won't go below it either, nor below the release installed: running it again with an older `--version` (or when GitHub's latest is older) stops, unless `--force-downgrade` is given.
- So a coordinator (or a compromised server) can only ever have a machine install a release signed with the release key: no newer than what's on GitHub, and at most one step back, soon after an update.

### Keeping up is part of membership

A member server drops out of the server directory, and players' launchers stop offering it, when:

- it doesn't install updates (`[federation] auto_update = false`, or no updater, e.g. not installed with the installer); or
- it still runs an older release a day after a rollout finished.

**Being delisted:**
- It keeps sharing friends, and players who already use it can still play there.
- It's listed again as soon as it runs the network's release.

**Turning updates off or on:**
- `install-server.sh --no-auto-update` turns them off for a server; `--auto-update` turns them back on.
- Under Docker, update the image and the directory follows.

### In the admin UI

**Releases** (under Operations) shows:
- the rollout's stage, as steps (canary, watch, the rest, done), with **Halt the rollout** and **Pause** beside it and the rarer actions (pin, skip the canary, update without a window, roll back) under **More**;
- each server's version, its updater's last result, and whether it's listed;
- every signed release seen.

**Actions:**

| Action | What it does |
|---|---|
| Pause / Resume | Stop or restart telling servers to update; they keep what they run |
| Pin / Unpin | A pinned rollout ignores new releases until unpinned |
| Skip the canary | Every server updates (in its update window) without waiting for the canary |
| Update now, without a window | The rollout goes out without update windows: each server when quiet, or within 2 hours; for urgent fixes |
| Update every server now | Every server installs the release at once, players on or not, without a window or the canary: games in progress are cut off as their server restarts (about two minutes). Relays go one at a time, the matchmaking server after the rest, the coordinator's machine last. Not for a halted rollout |
| Halt | Stop the rollout where it is |
| Roll back to … | Every server returns to the release before (from its kept copy, so no download), and the rollout is pinned there |
| Roll this out | Roll out an earlier signed release, with a canary, and pin it |
| Check GitHub now | Look for a new release now (and says why one isn't rolled out on its own) |


**Releases that need the installer once more.** The updater installs a release's programs but doesn't re-run `install-server.sh`, so a release that changes a machine's settings says so in its notes. 0.5.2 (the HTTPS tunnel's route, the reboots) and 0.5.5 (each relay's routes for signing in through it, `[role] sign_in`) are such releases: after the rollout, run the installer once on each machine it names, with its usual flags.

## Maintenance windows

Admins book a time a server will be down, or the whole network, in the admin UI's **Releases** page: what it's for (an update, or other maintenance), the servers, the start in the admin's own time (with UTC beside it), how long, and a note for players ("Moving to a faster machine"; an update window without one says "Server update"). A booking is a notice for players: the rollout installs releases in update windows (above), and any other work is the admin's to do.

**Update windows** are when releases go out, so book them ahead, say a regular weekly slot in each region's quiet hours, or one for the whole network. A whole network's update window is each server's too: launchers on every server are told, and the coordinator updates in it as well. A server restarts once, for about two minutes, early in the window.

**What players see:**
- **In the launcher,** from the start of the day it begins by their PC's clock, or 12 hours before it if that's earlier: a notice under the launch bar ("Maintenance today, 8:00–9:00 pm NZDT"), in their time zone and their PC's 12 or 24-hour clock, and a tag on that server in the server menu. From 30 minutes before, it offers the nearest server that stays up. While it's under way and the server doesn't answer, **Play** waits and offers that server; past its end with the server still down, "Taking longer than planned". The network's window says that friends on other servers, the server list and new names pause, and games carry on; it never stops **Play**.
- **In the game,** from 10 minutes before: a toast in the overlay with the time left, how long, and the note (each server hears its windows and the network's in its heartbeat answer, and tells its games in `/api/info`).

**Players see** an update window as one: "Server update today", their server restarting with a new release, down for about two minutes, and in the game "Server update in 5 min".

**Other maintenance:** no rollout starts an update on a server during it. Cancelling a window takes it off launchers within a minute.

## Support

On the community network's coordinator only (with the roadmap, `--roadmap`), players write to the admins from the launcher's **Support** page: one conversation per player (their identity), with the game's log and the launcher's log if they tick them (private details hidden on their PC, as reports' are). Only a player with an account on a member server can write: 20 messages an hour, 2,000 characters each, files up to 4 MB together. Files are kept up to 32 MB per player and 1 GB in all (past that, files of resolved conversations or over 30 days old go first, oldest first, their text staying; with none of those, a new message keeps its text only), and one address may send 32 MB of files a day; past either limit for the player or address, a message keeps its text only. The name admins see is the one the player linked by on a member server, not what their launcher says (a suggestion from someone not linked anywhere is from "a player"). Players sign what they send, and their reads of it, for the coordinator's name: the installer starts it with `--name <coordinator domain>`, so a signature made for another coordinator isn't taken here (without `--name`, a coordinator takes whatever name a request says, and warns when it starts).

The admin UI's **Support** page lists the conversations, unread first in the rail's badge. Opening one marks it read; it shows the player's accounts and their files to download. An answer is signed with the admin's name and the conversation then waits on the player; **Resolved** closes it until they write again; **Delete** removes the conversation with its files (it asks for your second factor again if the last was more than 10 minutes ago, and is in the audit log). To ask a player for something first, **Message** on their page (Players) starts a conversation, for any player whose account is linked to an identity; they see it the same way (launchers from 0.4.3). Players read answers on their Support page, a notice tells them when the launcher starts, and the game's overlay says so (the coordinator tells the player's server in its pulse answer). A new message from a player is posted to the alert webhook (name and first line, never files) unless report alerts are off.

Conversations go 180 days after they were last written in, and with the player's last account on the network.

## Roadmap and suggestions

Only the community network's coordinator keeps a roadmap: the installer starts it with `--roadmap`, and on any other coordinator the page, and the routes launchers use, aren't there. Its **Roadmap** page of the admin UI keeps the project's roadmap in four lanes: **Shipping**, **Next**, **Later** and **Requested**, each with the release it's for. Items are edited in place, shown to players or kept for admins, moved and deleted, and every change is in the audit log. An empty roadmap can start from the project's as it stood for 0.4.3 (delete every item to start over from it; that drops players' requested items too).

Players on the community network see the public items in the launcher's **Roadmap** screen (it's not shown on other networks) and send suggestions from it: an area, a title and the details, signed with their identity, three a day. Their suggestions land in the page's inbox with their name, server and launcher version; admins reply (the player sees the reply in their launcher), set the status (new, planned, done or declined), or promote one to a lane, where it starts hidden from players.

## Metrics

**Every minute, each server sends its coordinator:**
- players online, in a match and in a lobby;
- every live session's mode (Spies vs Mercs or co-op), room (match or lobby), map and game mode;
- online players per city;
- sign-ins, failed sign-ins, new accounts, failed joins, matches started and relayed traffic;
- the matches that finished since the last report: mode, map, game mode, start and end, the most players at once, and whether it was private;
- the machine's CPU, memory, load, disk, network traffic, and the server process's own CPU and memory.

**Every 10 seconds, a lighter pulse:** players online, in a match and in a lobby; the sign-in, account and match counters; and network traffic. It feeds the live figures and the Live events panel. Older coordinators answer 404, and the server tries again ten minutes later.

**Players and play sessions:** at start, every 5 minutes (what changed) and every 6 hours (the whole roster), each server sends its accounts (name, identity, created, last seen, online, time played, sessions, matches, ban) and its play sessions (sign-in to sign-out). Up to 2,000 players and 5,000 sessions a request; a whole roster that fits in one request also removes accounts deleted on the server. Older coordinators answer 404.

**Who played (older servers):** with each minute's metrics, each server sends a short id for every player online. The id is an HMAC of the player's account number under a key only that server has (`metrics.key`, made on first start), cut to 16 hex characters: the coordinator can count distinct players, new ones and returning ones, but can't tell who they are or match them across servers.

**Locations:**
- Each server looks up its players' addresses in [DB-IP](https://db-ip.com)'s free city database, on its own machine. It downloads the database to `geoip/` and refreshes it monthly.
- Only city counts are sent: addresses never leave the server.

**Pings:**
- The coordinator measures its round trip to each server every minute.
- Launchers report their own ping to each server when they look at the directory. The coordinator notes which city a report came from and keeps nothing else about it. It counts one report per launcher address and server every 10 minutes, so no one address can skew a city's figures.
- **Between the servers (0.5.9):** on a network with relays, each relay and the matchmaking server time the link to every other member every 15 seconds or so (a small signed ping on the link between them, answered beside the relay's traffic, a couple a second per member at most), and send the median of the last 10 minutes with their metrics: its quickest, and how many pings were answered and lost. A member that hasn't answered for 2 minutes drops out. The **Servers** page shows them as a table, a row per server measuring and a column per server measured (hover a cell for the quickest and the counts). Servers before 0.5.9 neither time nor answer, so their row and column stay empty.
- **Players' estimated ping to each other (0.5.9):** each relay also sends its medians to the matchmaking server every 30 seconds (server ids and milliseconds only), which keeps them for 2 minutes. When a player's overlay asks about their room (RoomConnections), the server adds an estimate of their round trip to each other player: both games' own round trips to their helpers, plus the median between the two relays when they're on different ones (the mean of what either relay, or the matchmaking server for its own links, measured). It gives one only where the traffic goes through the helpers and every part is known: both relayed, or one relayed and the other direct at the same helper. Two direct players reach each other straight, and a direct player at another relay is reached by a path no server times, so they get none, as does a pair of relays with no median yet. Nothing about addresses is sent. A matchmaking server before 0.5.9 drops the relays' medians and estimates nothing, and the overlay then shows no ping for other players.

**Player addresses, relay against matchmaking (0.5.9):** when a player signs in to the network's matchmaking server, and a relay elsewhere reported them in the last 10 seconds, the server compares the address the relay saw them at with the one they signed in from. The same address, or another in the same /24 (carrier-grade NAT can give a player a different public address towards each server), and the relay's word is taken: the address the relay checked is the one other players are given. Further apart (a VPN such as Cloudflare's WARP, a mobile network) and it isn't: the player's game keeps the address it registered, which other players may not reach. The matchmaking server counts every check by relay (checks, the same address, the same /24, further) and sends the counts since it started with its metrics; the **Servers** page shows them under *Player addresses: relay against matchmaking*. The `relay_address_mismatch` session event names the players further apart, once in 10 minutes each, so counting those events understates them; `scripts/join-stats.sh` lists the events by relay.

**History:**
- Samples are kept for a week.
- Hourly summaries are kept for 400 days, for the 30-day and one-year views. They keep each hour's bytes in and out, relayed bytes, peak rate and five-minute rates, so the bandwidth report stays exact after the samples are gone.
- Players per day (by anonymised id, with minutes played), play sessions, finished matches, admins' player actions and resolved alerts are kept for 400 days too.
- Players' global stats (for the leaderboards) are kept for good, until an admin removes someone's.
- The live points and events (from the pulses) are kept a day, so restarting the coordinator keeps the live view.

### Reports

- **Bandwidth:** data in, out and relayed per hour, day or month; totals, the peak, and the 95th percentile of five-minute rates (what burstable plans bill); a row per day (per month over a year), and a CSV export. Set each server's monthly allowance in TB to see how far through it the month is and where it's heading.
- **The map** (Overview, and Players & map with **Now**): night is shaded as it is now, deepening through the twilights, with the sun where it's overhead. Each player online has a marker (green in a match, blue in a lobby, grey in the menus); hover for their name, server, city, what they're doing and with whom, how long they've been on, how their game is reached (direct, relayed, or not registered for online play) and the time of day there. The other periods show time played by city.
- **Players & map › Report & map:** players per period, daily average, new and returning players, time played per player per day, the peak; sign-ins and failed joins per day; a heatmap of when people play, in your time zone; median pings by city; the live map. Time played comes from play sessions for servers that send them (from the first whole day they did), else from a sample each minute.
- **Players & map › Matches:** finished matches per day by mode, matches started, their average length and players, private and public, by mode, game mode and map (name maps as you identify them).

### Players

**Players & map › Accounts** lists every server's accounts: search by name, account number or identity; filter by server, online or banned; sort by last seen, time played, name or when they joined. An account's identity is the same on every server, so the list shows where else the player has an account.

Pick a player for their sessions, time played each day of the last 30, their other accounts and what admins did to them, and to act:

| Action | What it does |
|---|---|
| Kick | Signs them out; they can sign in again |
| Ban | Signs them out and refuses sign-in for 1, 7 or 30 days, or for good, with a reason they see. Optionally every account of theirs |
| Unban | Lifts a ban |
| Reset password | Their server makes a temporary password, shown once to the admin who asked, to give them privately. The coordinator forgets it once shown (or after an hour) |
| Rename | A new name (3 to 24 letters, digits, _ - .), not one another player holds on the network; friends on other servers see it |
| Delete | Removes the account for good (type the name to confirm) |

The server carries an action out when it next sends its pulse (within 10 seconds) and says how it went; the page follows it. An action the server doesn't answer within an hour expires. Every action is in the audit log; ban, reset password, rename and delete ask for your second factor again if the last was more than 10 minutes ago.

**Bans that hold for the PC** (0.5.0): the game and the launcher send hashes of the PC's hardware ids when they sign in, never the ids, and the coordinator keys them again with its own secret before it keeps them. A new account on a banned player's PC is banned too, while that ban runs. The hashes are salted per server (by the server's host name, with its id when it reports one; a server can't borrow another's), so one server's hashes mean nothing to another and no server can link a player across servers by their PC. On a network with one matchmaking server everyone signs in to (the community network's), this changes nothing. **A network with several game servers doesn't match one PC across them:** a PC is matched only with accounts on the same server, while a ban on the player's identity still reaches every server.

### Sessions

**Sessions** shows each player's time on the servers over the last 6 hours to 7 days, on one server or all: a row per player with when they were online, the rooms they were in (a party, or a co-op or Spies vs Mercs match; hatched when private, faded when alone; hover for whose it was and who else was in it), and marks for searches, stats written (a mission or match played to its end) and problems. Click a row, or a problem, for that player's events in order: each room says whose it was, the map and game mode, who else was in it (and for how long, when only for part of it), and how the player's stay ended (left, removed by the host, the room closed, the connection dropped, the game restarted or crashed, timed out, the server restarted, or still in it). A match there links to **its own page**: every player's side of it in one list, from opening to the end. Server trouble (alerts, and times a server's API didn't answer the coordinator's pings) is shaded behind the rows.

Each room someone joined also says how their game reached the host's (hover it): each one's ping to the server, as their game measured it (0.4.2 games; older ones show `?`), and whether the server's relay carried their traffic. For a relayed pair it shows their round trip through the relay (one's ping plus the other's) and the least a direct round trip could take over the distance between them (from where their addresses are; never sent to the coordinator). **Relayed round trip**, at the top, is the median of those over the period, with how many joins were relayed: the difference between the two is about what the relay costs those players. Players see their game's own ping to its relay on the overlay's Server tab (F5, **Ping to your relay**, and *relay … ms* in its header); its **Server response time** is how long the server takes to answer the overlay, the server's work included, not a ping.

Above it, **Problems** lists what went wrong, worst first in each level:

| Level | What |
|---|---|
| Problem | A player couldn't sign in (each reason and how often: an outdated client, too many attempts, banned...); a join that failed, with the game's code; a player who dropped out of a match: their relayed traffic fell, then they left the match without it ending (no stats written); a game nobody could reach: it went online (opened or joined a room) but never registered for online play (NAT helper), or its registration lapsed while it was still signed in (joins with it fail with CONNECTION_FAILED until it registers again; restarting the game does). A game that goes offline (back to the main menu) or quits tells the helper, so neither shows then, nor does a lapse left over from before a restart |
| Warning | A game that signed in again while still in a match (it restarted or crashed); a request the server failed to answer; an invitation that never reached the player (offline, or out of the online menus); an invitation with no room to join; a game that went quiet in a match with others still in it (a crash, or their connection lost) |
| Note | A player refused who then got in; two players who searched for the same mode on different servers within five minutes and both found nobody; a public match its host waited in alone for a minute or more |

**A match that lets nobody in** (0.5.9 matchmaking servers): when joins into a public match under way fail to connect (CONNECTION_FAILED, or the add-on seeing the join give up) from two or more networks within 10 minutes, the first two networks' failures at least 120 s apart, and no join into it has worked since, the server leaves it out of searches, the Matches tab and joins from an older list for 10 minutes. Invitations and a friend's join still go there. It counts only joins into a match the server itself gave that joiner (not their own, not one handed on by a host migration); players at one address count as one network; a joiner whose join into another host also failed in that time, or whose game can't reach that host at all, doesn't count, nor do the failures of one who already helped hide three matches in the hour. A full or private match, and one failure alone, never count. The 120 s tells it from a host going away, whose joiners fail seconds apart. It's back when a join into it works, its host's connection is replaced (a new tunnel or game connection, a move to the relay), it ends, its host signs out, or after the 10 minutes. The host's row gets an *unjoinable* event each time, with the reason it came back, and the search event counts the matches it left out.

**The game's own side** comes on the timeline too: unless the player turned it off (launcher **Settings › Feedback**), their game sends its warnings, errors and network lines (the NAT helper: registering, its silence, address changes; the router's port mapping), and what it's doing (the game session it's in, a save at each checkpoint or mission's end, achievements, the overlay opening; 0.4.3 games) every few seconds, redacted on their PC as reports are. They show as marks on the player's row, and the game's errors as warnings in the list, so a failed join can be read from both ends. The server keeps 60 lines a minute per player at most, and a line repeated within ten minutes once, with a count.

**The game's log around a problem:** players who send the game's diagnostics (launcher Settings › Feedback; 0.4.3 games and servers) have their game send the last 15 minutes of its log when the server sees a problem for them: a failed join, their registration lapsing, their relayed traffic stopping, or their game dropping and coming back. At most once an hour and four times a day per player. It arrives as a report under **Reports › Game logs** (not open, not posted to the webhook), with the server's lines and summary as a player's report has, the call tracing left out and private details hidden on their PC; the player's row on Sessions says "Sent its game log" with a link to it. It doesn't count against the player's own five reports a day.

Servers record these as they happen and send them to the coordinator every few seconds. They keep them until the coordinator has them, so an outage loses none, and repeat events (an outdated client retrying its sign-in every few seconds) come as one, with a count. The coordinator keeps them 14 days, then moves them to its archive bucket when it has one (`FE_ARCHIVE_R2_*`; see RETENTION-PLAN) and keeps them in the database when not, and past a million for a server it sheds the oldest log lines and room updates, never joins, sign-ins, crashes or fair-play events. The relay sees only relayed players' traffic, so a dropout between two players connected directly shows only as their leaving.

### Crashes

**Crashes** lists every player's crashes and freezes from the last day, 7 or 30 days, grouped by where in the code they happened (`Blacklist_DX11_game.exe+0x6f205a`; a freeze by its first frame in the game's code), most players first. Games from 0.5.0 on send the previous run's crashes when they next start, so a crash that closed the game is seen too, and players who never send a report count (the same agreement as the diagnostics: launcher **Settings › Feedback**; the lines are redacted on their PC). Each group says how many players it hit, how often, how often it ended the game, which releases and servers, and opens to the latest one's details: what the game was doing (in a match or not, the session, the mode and map, how long after the start and its last save), the registers and the code bytes where it happened (what each register points to, so a null or freed pointer shows at once), its callers found by the saved frame pointers, the addresses on the stack, and the reports the same players sent within three hours.

**Mark** a group **fixed in** a release (a crash from that release or later then shows **seen again**: the fix doesn't cover it), **known** (nothing to do: an audio driver's) or **watching**. **To look at** shows the groups not marked, watched, or back after a fix. Marks are in the audit log; the crashes 0.5.0 fixes come marked.

**Crash fixes in players' games:** each 0.5.0 game says which of the add-on's crash fixes went in (a minute after it starts), and how often each kept it going (every two minutes, when that changed). The table has each fix's count, the players it helped and the runs counted, and the builds (`Blacklist_DX11_game.exe 0.5.0`) where it didn't go in, which is how a game update that moves the code shows up.

**Exit code only:** a game that ended with a crash's exit code (an access violation, a stack overrun or fail-fast, a heap corruption, a C++ exception left uncaught; not Ctrl+C, Windows closing it, a missing DLL or an antivirus) and left no crash record is a crash of its own, grouped as *Exit code only, no crash record: 0x…*. A crash Windows ends at once (0xC0000409) never reaches the add-on's handler, so only the exit code shows it. The code comes with the launcher's report at the game's close (the beta log, or its question after a crash's code); a crash record of that player's from 30 minutes before to 5 minutes after, or one in the report's own logs, makes it the same crash, two reports of one player with one code within 10 minutes are one close, reports sent from Settings aren't read, and one after the game said it was closing is listed with the teardown crashes. They count in the totals (*by exit code only* beside them) and in Game health's crashes per day. An exit the launcher reports as *unknown* is a game it didn't start itself (through Steam, as administrator, or before the launcher restarted): it had no exit code to read.

Players' rows on **Sessions** show both as marks too.

### Live

**Live matches** shows every room open now on every server, refreshed every 10 seconds: each match's map and game mode, public or private, its host, every player in it (with their ping to the server; blue when the relay carries them, red when their game isn't registered for online play), and how long it's been open, then the parties. Players online but in no room are listed under their server as in the menus. **Timeline** opens the match's page. Servers send these with their pulse (0.4.3 servers; older ones show nobody's rooms).

### Loadouts and progress

From 0.4.3 the game uploads its **ShadowNet snapshot** about once an hour, when it's back in the menus: the player's owned items and attachments, their loadouts, their store purchases and their challenge progress (JSON, about 135 KB; the game's own ids for items and challenges). The game never reads it back; it was for Ubisoft's ShadowNet companion app. The server keeps each player's latest and passes it to the coordinator, where an admin sees it on the player's page (**Players**, the player, **Loadouts and progress**): counts of each, and the snapshot itself. Players don't see it anywhere yet. Snapshots not updated for 90 days go.

### Leaderboards

Servers forward every stat the game writes to the coordinator, which keeps each person's stats across the network: one entry per identity, however many servers they play on (see [friends.md](friends.md#the-coordinators-api)). The stats are kept for good.

**Players & map › Leaderboards** shows the top 100 of a global leaderboard: pick the leaderboard (solo and co-op high scores and best times, Spies vs Mercs total score, the ladders' time played, wins, deaths from above, takedowns, kills, total score and objectives) and the mission, game mode or ladder; each shows how many it ranks. Best times read m:ss, time played in hours.

**Remove stats** (on a row) removes everything the network keeps for that person, on every leaderboard: a cheater's, say. It asks for your second factor again if the last was more than 10 minutes ago, and is in the audit log. It can't be undone. Their servers keep their own copy, and games they play afterwards count again, so ban them too if they shouldn't come back.

### Alerts

The coordinator checks every minute. An alert opens when its condition starts, updates while it lasts, and resolves itself when it ends:

| Alert | When |
|---|---|
| Offline | No heartbeat for 3 minutes (servers seen in the last week) |
| CPU | Over 90% in at least 3 samples within 5 minutes |
| Memory | Over 90% |
| Disk | Under 10% free |
| Sign-ins refused | 30 or more in 10 minutes |
| Traffic allowance | 80% or 100% of the month's allowance, or on course to pass it |
| Update | A server's update failed or was rolled back, or a rollout halted |
| Crash | A crash or freeze in players' games, not marked on **Crashes**, that hit 3 or more players in the last day; or one marked fixed seen again in its fix's release or later |
| Match unjoinable | A server is hiding a public match that lets nobody in (see [Sessions](#sessions)), while it stays hidden; no player names |

Open alerts show on the Overview and as a badge on **Alerts**. To have them posted to a chat, paste a Discord or Slack incoming webhook under **Alerts**: it must be https and reach a public address. Changing it asks for your second factor, and **Send a test** checks it. Players' reports can go there too (see [Player reports](#player-reports)).

The game reports maps and game modes as numbers. Name them under **Playlists** as you identify them; the names apply everywhere.

## Player reports

After a game session with problems (a failed join, a relayed connection, a crash, a refused sign-in, a different version of the game, a disconnect), and now and then after a normal one, the launcher asks the player how it went. They can rate it, tick what went wrong (couldn't join, lag, crash, connection, game version, sign-in, other) and say what happened, and choose whether to attach their logs. The launcher sends the report to the server they played on, which adds its own log lines about that player and a summary of their recent session, and forwards it to its coordinator (`POST /v1/reports`, see [friends.md](friends.md#the-coordinators-api)).

**What's in a report:**
- the player's account number, name and identity on that server;
- their rating, the problems they ticked and their comment (up to 2,000 characters);
- why the launcher asked (e.g. `failed_join`, `relayed`, `panic`, `exit_code`, `routine`);
- the launcher's and client's versions, the game's build, Windows version and language;
- the server's summary of their session, and its log lines about them;
- the logs they chose to attach: up to 8 files, 4 MB each.

**Redaction happens on the player's PC:** the launcher redacts the logs before they leave it, and attaches them only if the player agrees: home folders (`C:\Users\<name>`, `/home/<name>`) become `<user>`, the PC's and the Windows account's names become `<private>`, and public IPv4 addresses other than the server's lose their last two numbers (`122.58.x.x`). LAN addresses stay (they show players on one network). The player can read every file before sending. What's attached: the client's log and the one before it, `bl-dataversion.txt` (only when the player turned on data version logging, Advanced › Hooks), the launcher's log, the launcher's checklist and the server's summary of the session; each is cut to its last 3 MB, and they come to 3.5 MB at most compressed (the log before goes first). The coordinator stores what it's sent as it is; it checks sizes and names, and that each file decompresses to what it says.

**Where it's kept:**
- The report in the coordinator's database; the files on disk in its data folder (`reports/<report id>/<name>.gz`, gzip as received; `/var/lib/5th-echelon-coordinator` with the installer).
- Reports and their files are kept 90 days, removed with the hourly rollup.
- The files take at most 2 GB: past that, the oldest reports' files go first, and their reports stay (the page says the files were removed).
- Each server may send 120 new reports an hour.

**In the admin UI, under Reports:** the open reports (or resolved, or all), filtered by server or problem, or searched by player, comment, identity or report id; the badge on **Reports** counts the open ones. A report shows what the player said, why they were asked, their client, a link to their account under **Players**, the server's summary and log lines, each file (view it in the page, the first 2 MB, with a search; or download it), and the player's other reports (the same account, or the same identity on any server). **Resolve** or **Reopen** it with a note (admins only), and a **reply** the player reads in their launcher (Settings › Feedback › Your reports, and a notice when it arrives; launchers from 0.4.3 that sent an identity); **Delete** removes it and its files (it asks for your second factor again if the last was more than 10 minutes ago). All three are in the audit log.

**Alerts:** with the alert webhook set (see Alerts), each new report is posted to it, e.g. "📝 Report from Player1 on eu: couldn't join, lag — "couldn't join my friend"", with a link to it. Under **Alerts › Player reports**: post the reports rated bad or with problems ticked (the default), all of them, or none. Past 5 in a minute, the rest wait and go together in one message ("7 new reports …") a minute later. A player's words can't ping anyone: mentions are broken up.

## The admin UI

### Finding your way

The side menu groups the pages: **Inbox** and **Players** first, then **Support** (Support, Reports, Chat and names), **Network** (Overview, Servers, Live matches, Sessions, Traffic), **Game health** (Crashes) and **Operations** (Releases, Roadmap, Alerts, Admins and security). Counts beside them say what's waiting. The top bar finds a player by name, account number or identity (press `/` to jump to it), and shows who's playing, the live connection, the colours (system, light or dark) and who's signed in.

**Inbox**, the first page, gathers everything waiting on an admin: support conversations whose turn is yours, open player reports, reported chat messages, crashes of the last week not marked (or seen again since their fix) and open alerts, newest first. Filter it by kind or server; `j` and `k` step through it and `o` opens the one picked on its own page. Picking one deals with it beside the list: answer the conversation, resolve or reply to the report, dismiss, delete or mark dealt with a chat message; crashes and alerts link to their pages.

A player's page (from Players, the search, a report or a conversation) has their state at a glance (online and where, bans, mutes, support, fair-play flags, their accounts), the actions (message, kick, ban; rename, reset password and the rest under **More**), and tabs: **Activity** (the last 5 days as the Sessions page sees them, a row a day, and what went wrong), **Sessions**, **Moderation**, **Fair play** and **Loadouts**.

**Fair play** lists what the player's game reported, report only. The same finding is folded into one line, with a count and when it was first and last seen.

Lines that came while the player was in a match **with other players** are marked so and listed first. Cheating alone in single-player co-op hurts no one; in a match with others it does.

The checks from 0.5.8:
- **Known trainer:** the game's code changed where a public cheat table or trainer patches it, named by what it does and whose it is, e.g. "no recoil (FLiNG; +0x94cbd5)". The report lists the DLLs loaded from outside Windows, with a hash of each file, so an injected trainer DLL can be recognised the next time.
- **Cheat tools:** known cheat tools running beside the game (Cheat Engine, its trainers, CheatEvolution, ALI213's, WeMod, Cheat Happens' MT-X, trainer windows naming the game, DLLs injected into it). From 0.5.9 a window a web browser owns doesn't count by its title (a search for a trainer isn't one running). Only the names of recognised tools are sent, never a list of the player's programs, and the launcher tells every player once that this happens and why.
- **Ammo held:** the player's weapon kept the same ammo across 15 shots with nothing refilling it. This catches trainers that write values instead of code.
- **Teleporting:** the player's own character jumped more than 1,500 game units between two samples (a tenth of a second; running covers about 65) and stayed there. Respawns, new characters and snap-backs aren't counted. A mission may move you once, so it's reported from the second jump in a match.
- **Value held:** health, the execute meter or gadgets kept by a tool:
  - **health** put back up right after a hit, three times in a match: the game keeps the health a hit left, and regen waits seconds. From 0.5.9 only a hit of at least a tenth of the health (and 5 points) with nine tenths of it back within half a second counts, and never below 0 (co-op's downed state): 0.5.8 counted any rise, and its reports were the game's own rises of a few points (the line has no "from");
  - **the execute meter** still full after two executes that use it up;
  - **gadgets** replaced by a new one of the same kind within half a second of being used, three times; or a gadget group listing the same item twice.

Content unlockers (maps, weapons and DLC unlocked, e.g. SCB Unlocker's `Blacklist_unlock.dll`) are treated as mods and never reported: they have nothing to do with online play. Weapon reports from games older than 0.5.7 are dropped by the server; their weapon check read the wrong objects.

**Weapons** (the cheat switches on a weapon: unlimited ammo, no reload, no spread, full accuracy, infinite penetration): from 0.5.9 only the player's own weapons are read, and the line says whether the switch was on when the weapon was first seen or turned on during the match. 0.5.8 read every character's weapons, and the game marks a gun unlimited in other players' games: every one of its first reports was `m_bUnlimitedAmmo` on someone else's gun (often the same one from most players of a match).

**Not counted:** 0.5.8's weapon reports naming only `m_bUnlimitedAmmo` ("live weapons with a cheat switch on: …"), and its health reports whose rise is too small to be a hit undone (or below 0, co-op's downed state), are listed faint with the reason, and left out of the Fair play pill, the home page's meters and the Sessions page's warnings. From 0.5.9's coordinator, older add-ons' noise is marked the same way: code reports of the changes found at the game's start ("… to the game's code since the game started …", before 0.5.7: mods and tools loaded with the game, told as `mods` since), weapon reports in the old wording that name no weapon or only objects that aren't weapons (`(Package)`, `(None)`, a property), and reports of only co-op's own character states (`m_bStateInvisible`, `m_bStateUnhittable`, `m_bGodModeOverride`, `m_bOverrideHealthTuning`) stored before 0.5.6 reached players (26 Nov 2026, 02:00 UTC). So is every name report of a game about its own player ("this game shows its player to the others as …"): each one since 0.5.7 named another player in the same match, so the check can take another player's character for the own one. A name another player's game saw still counts. They stay in the database: nothing is deleted.

### Turning it on

The admin UI is served by the coordinator on its own port (127.0.0.2:8701, a loopback address the game server's sandbox can't reach), at a name of its own, and only through Cloudflare.

1. **Choose a name one level below your domain**, e.g. `scbl-metrics.example.com`. Cloudflare's free edge certificate covers `example.com` and `*.example.com` only, so a name like `metrics.scbl.example.com` fails with a TLS error (unless you pay for Advanced Certificate Manager).
2. **Add the DNS record, proxied.** In Cloudflare, add an A record for the name pointing at the coordinator's machine, **Proxied** (orange cloud). Under **SSL/TLS**, set the mode to **Full (strict)**.
3. **Make an Origin CA certificate.**
   - In Cloudflare, go to **SSL/TLS › Origin Server › Create Certificate**. Keep "Generate private key and CSR with Cloudflare", add the name (or `*.example.com`), and choose PEM.
   - Save the certificate and the private key as two files, and copy them to the server yourself (`scp origin.pem origin.key root@server:`).
   - The key is a secret: never paste it anywhere else.

   Let's Encrypt can't reliably certify a proxied name: its TLS-ALPN challenge never passes through Cloudflare. The Origin CA certificate is free, lasts up to 15 years, and is trusted by Cloudflare, the only client this site accepts.
4. **Run the installer** on the coordinator's machine with the name and the certificate:

   ```sh
   sudo bash install-server.sh --metrics-domain scbl-metrics.example.com \
     --metrics-cert origin.pem --metrics-key origin.key
   rm origin.key origin.pem
   ```

   - **Checks:** that the certificate covers the name and matches the key.
   - **What it keeps:** its own copy under `/etc/caddy`, with the key readable by Caddy only, which later runs reuse.
5. **Optional extra gates:**
   - **Authenticated Origin Pulls:** turn it on in Cloudflare (**SSL/TLS › Origin Server**), and run the installer with `--cloudflare-origin-pull`. Caddy then refuses any TLS connection without Cloudflare's client certificate.
   - **Cloudflare WAF rules, or a [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/) policy:** a second check before the UI's own sign-in.
6. **Add yourself:**

   ```sh
   sudo bash install-server.sh --add-admin yourname
   ```

   This prints a one-time setup link. It works for 24 hours. An admin added here is an **owner** (see Owners and admins).
7. **Set up your sign-in.** Open the link, choose a password, and add a passkey (recommended) or an authenticator app. Save the recovery codes it shows you.

**Cloudflare leaves the pages as they are:** the admin UI sends `Cache-Control: no-store, no-transform`, so Cloudflare neither caches it nor adds scripts of its own (Web Analytics, bot detection, Rocket Loader), which the UI's content security policy would block.

**Caddy refuses requests that don't come from Cloudflare's addresses**, so nobody reaches the UI straight from the internet. That's Cloudflare as a whole, though, not your zone: someone with a Cloudflare account of their own can point a proxied name at the server's address, and their requests come from Cloudflare's addresses too, past your zone's WAF rules and Access policy (Authenticated Origin Pulls with Cloudflare's shared certificate doesn't tell zones apart either). The UI's own sign-in (password plus a passkey or authenticator app) is what keeps them out. The client's address and country are Cloudflare's (`CF-Connecting-IP`, `CF-IPCountry`), and are only as trustworthy as that.

### Signing in

**What signs an admin in:**
- A password (12 characters or more, Argon2id) and a second factor:
  - a passkey (Touch ID, Windows Hello, a security key or a phone);
  - an authenticator app code (each code works once);
  - a recovery code (ten, each works once).
- Or a passkey alone: it verifies the admin with a PIN or biometric, so it's two factors on its own.

**Every account always keeps a second factor**, and a new admin must add one before seeing anything.

**Sessions:**
- They end after 30 minutes idle, 12 hours in all, or when the session's country changes.
- Sessions are listed under **Admins and security**, and any can be ended.

**Sensitive changes ask for a second factor again** if the last was more than 10 minutes ago:
- adding or resetting admins;
- sign-in restrictions;
- rollbacks, and pausing, pinning or halting the rollout;
- the alert webhook, and which player reports go to it;
- removing servers;
- banning, renaming or deleting a player, and resetting their password;
- removing a person's stats.

**Failed sign-ins:**
- Five from one address lock that address out of the account for 15 minutes, doubling after each further failure; the admin can still sign in from elsewhere. Fifty from everywhere together lock the account itself the same way.
- Wrong second-factor codes (authenticator or recovery) count for the account from everywhere: five within a day make the codes wait 15 minutes, doubling after each further one. Signing in again doesn't give more tries, and a sign-in from another address doesn't clear them.
- A locked sign-in is answered as a wrong password (so nobody learns which names are admins); the audit log has it as "sign-in refused".
- Sign-in attempts are also limited per address.

**Everything is in the audit log** for 400 days: sign-ins, failures and changes.

### Owners and admins

Each admin is an **owner** or an **admin**, shown on **Admins and security**.

- Only owners add admins, reset another admin's sign-in, disable, enable or remove an admin, change roles, and change the security settings on that page: where admins may sign in from, and which client builds servers take (Client builds; any admin can still allow a developer's identity other builds from their player page).
- Admins do everything else (players, reports, support, servers, releases and so on), and see the admins and the settings read-only. The server refuses them, not just the page.
- `--add-admin` adds an owner (the server's operator). An owner adding someone in the UI picks the role; it's admin unless they choose owner.
- An owner can make an admin an owner, an owner an admin, or step down themselves; nobody raises their own role.
- The last enabled owner can't be demoted, disabled or removed, so someone can always manage the admins.
- Role changes are in the audit log. Admins added before roles came in (0.5.0) are all owners.

### Where admins may sign in from

Under **Admins and security**, an owner can limit the admin UI to address ranges (e.g. your home's address) and countries.

- Every request is checked, the sign-in page too. A request from anywhere else gets a refusal and nothing more.
- Rules that would lock out the admin saving them are refused.

### When something's wrong

| Problem | What to do |
|---|---|
| Every admin locked out by the restrictions | `sudo bash install-server.sh --admin-open-access` clears them |
| An admin lost their second factor | On the machine: `sudo bash install-server.sh --reset-admin NAME` clears their sign-in and gives a new setup link. An owner's **Reset sign-in** clears it and signs them out (e.g. a lost laptop), but gives no link: the link comes from the console only, so one admin can't take over another's account |
| Cloudflare shows error 525 | Caddy has no certificate for the name: install an Origin CA certificate (step 3) |
| A TLS error before Cloudflare answers | The name is two levels deep, which Cloudflare's free certificate doesn't cover: use a one-level name (step 1) |
| `ERR_HTTP2_PROTOCOL_ERROR` right after switching the record to proxied | Your computer still has the server's own address cached, and Caddy drops anything that isn't from Cloudflare. Flush your DNS cache (macOS: `sudo dscacheutil -flushcache; sudo killall -HUP mDNSResponder`) |
| "is an admin already" from `--add-admin` | They were added before: `--reset-admin NAME` gives a new setup link |

### Live updates

The dashboards keep themselves current: the page holds a WebSocket to the coordinator (`/api/live`) and changes in place, with no reloading.
- **Overview and server status:** sent within a couple of seconds of a server's heartbeat (every 30 seconds) or metrics (every minute).
- **Charts:** fetch their newest points when a server reports new numbers.
- **Audit log and Admin activity:** new entries appear as they happen.
- **Live figures and Live events:** players online and bandwidth now, from every server's 10-second pulse; events like "6 players signed in" or "a match started" are counts only.
- **Alerts:** appear and resolve as the coordinator raises them.
- **Reports:** new players' reports appear in the list, and the badge on **Reports** follows.

The badge at the top right says whether it's live. The connection uses the same sign-in as the rest of the admin UI: it ends when the session does, and only the admin UI's own site may open it (the browser's `Origin` is checked). Behind Caddy and Cloudflare, WebSockets pass through as they are.

### Privacy

**What the admin UI shows:**
- counts, cities, and the names of admins;
- each server's accounts: names, identities, when they played, bans; never players' addresses or passwords.
- players' reports: what they said, and their logs and the server's.

**What's stored:**
- Players' locations are city counts. The live map's list of who's online (name, city, what they're doing) comes with each server's pulse and is kept in the coordinator's memory only, the latest for each server: it's never stored.
- Each server's accounts and play sessions, as it reports them (see Metrics), so admins can manage players.
- Players' session events (sign-ins, rooms, searches, joins, invitations, problems), with their names but no addresses, for 30 days on the coordinator (a few days on each server), and their game's warnings, errors, network lines and game-state lines (session, saves, achievements), redacted on their PC, unless they turned that off.
- The per-minute "who played" ids are a per-server keyed hash of the account number, with minutes played per day; the reports count players per server, so someone playing on two servers counts twice.
- Launchers' ping reports keep only the city and the round trip.
- Each player's latest ShadowNet snapshot (loadouts, owned items, purchases, challenge progress; game ids only), admins only, for 90 days after it last arrived.
- Players' support conversations (what they wrote, the admins' answers, the logs they chose to send), admins only, for 180 days after the last message, and deleted with the player's last account on the network.
- The game logs players' games sent when something went wrong, unless they turned the diagnostics off (kept as reports are).
- Players' reports, with the logs they chose to attach (redacted on their PC) and their server's log lines about them, for 90 days (see [Player reports](#player-reports)).

IP geolocation by [DB-IP](https://db-ip.com), CC BY 4.0. The world map is [Natural Earth](https://www.naturalearthdata.com) (public domain), via [world-atlas](https://github.com/topojson/world-atlas) (ISC).
