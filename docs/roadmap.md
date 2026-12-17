# Roadmap

What's being worked on next, roughly in order. Plans change as testing and the game's own code turn things up; the [issues](https://github.com/JDevWebb/5th-echelon-enhanced/issues) have the details, and ideas are welcome there.

## Next

### Dedicated servers

In beta from 0.5.7: Spies vs Mercs matches on servers instead of a player's PC, with no host advantage, no host migration, and every hit refereed by the server. The other online modes come to the beta in turn; co-op and the campaign stay player-hosted. Ask to join from the launcher's Play screen or **Settings › Beta testing**.

### Failover for the coordinator

The community coordinator behind Cloudflare, with standby coordinators on the relays ready to take over ([failover](failover.md)), as the matchmaking server has from 0.5.0.

## Later

### Code signing for Windows

A signed `launcher.exe` and client DLL, so antivirus programs stop guessing (see [Antivirus warnings](../README.md#antivirus-warnings)). Until then, each release is sent to Microsoft for review.

### More relays

A relay comes, or comes back, where enough players are far from the five (Falkenstein, Beauharnois, Santiago, Singapore, Seoul).

## Cross-region play

From 0.5.0 the community network is one matchmaking server with relays near the players, so every region's players find each other. The research is in [research/cross-region.md](research/cross-region.md). The plan was three steps, the first two done:

1. **Cross-server invites, with an assisted switch** (0.4.x). An invite from a friend on another server reaches you through the coordinator; accepting it moves you to their server and starts the game there. Both players then play on one server, with everything that already works. Small, low risk, and the first to come.
2. **One matchmaking server for the community network** (0.5.0), with the regional servers kept for what needs to be close: the relay and the internet-play helper. Matches already run peer to peer, and matchmaking doesn't need a low ping, so everyone in the network could find everyone. Most of the work is splitting the relay and helper from matchmaking.
3. **Session sharing between independent networks**, last and only if there's a need: servers run by different people mirroring each other's sessions. The hardest and riskiest of the three.

Also worth an experiment: switching servers without restarting the game.

## Game features the server doesn't have yet

- **Uploading content** (`UserStorage`) works from 0.4.3: what the game uploads is its ShadowNet companion snapshot (loadouts, owned items, purchases, challenge progress), which it never reads back. Servers keep each player's latest for their admins; what to do with it for players (a profile, challenge leaderboards) is open.

## Running servers

- **The admin UI:** more reports as operators ask for them; the bandwidth, players and alerts reports are new.
- **Relays** for the community network follow the players: Silicon Valley and Sydney were retired in 0.5.7 for lack of use.

## On hold

Planned, and waiting until players need them.

### Settings of our own, apart from the original launcher's

The launcher and the original 5th Echelon launcher both keep their settings in `uplay.toml` in the game's folder, which the game's client reads too. Each one resets the other's: this launcher backs up a file it didn't write (`uplay.toml.old`) and starts over, and the original rewrites the file in its own format. Players who switch between the two lose their settings each time. For now: use one launcher.

The fix, if players ask for it:
- **A file of our own,** say `5th-echelon-enhanced.toml`, for this launcher and its client. The name is in one place (`hooks-config`).
- **Moving over:** the first start copies this launcher's settings out of `uplay.toml` into the new file, and puts the original launcher's backup (`uplay.toml.old`, when it's the original's) back as `uplay.toml`, so its profiles return.
- **Then:** no more starting over for the original's files (`fresh_start`), and the docs that name `uplay.toml` (`AllowDataMismatch` among them) updated.
- **What stays shared:** the game loads one online DLL (`uplay_r1_loader.dll`), and each launcher installs its own. This one replaces it every time it starts; started from the original launcher, the game may run this one's client with this one's settings.

## Done recently

- **0.5.10:** the code check no longer exhausts a DirectX 9 game's 32-bit address space and a co-op Extraction crash is guarded; private Co-op invitations from non-friends work on servers open to everyone; a normal game exit now tells the server, so crash views leave out the game's own shutdown; fair play no longer reports 0-byte code changes, other players' names, unlimited ammo the game itself gives a weapon, or missing heartbeats after a gap in a game's messages; mouse turning at any frame rate, no camera shake and a wider field of view become standard game options, and a new option fixes slow Spy turns at high FPS; stalled sign-ins move to a relay, and admin views use 14 days of live data. See the [release notes](releases/v0.5.10.md).
- **0.5.9:** no more lobbies full with a seat empty (a player whose join never got in stays counted no longer), host migrations that leave out the players the new host dropped, games that reach players at every relay without the launcher's relay pick, and a player who still can't moved to the relay at the first failure; fair play without 0.5.8's noise (the weapon check reads only your own weapons, held health only a hit undone, and 0.5.8's noisy reports not counted); public matches that let nobody in left out of searches; the relays and your ping to each in Settings › Network, overlay pings that say what they are, with an estimated ping to the players in your match; games that just stop recorded as silent ends; two new game options for Spies vs Mercs, off until chosen: a holographic sight fix for mercs and a quick-drop EMP on the whistle key for Classic spies. See the [release notes](releases/v0.5.9.md).
- **0.5.8:** the game's lost content for every player (the pre-order, DLC and Uplay-reward weapons, suits, skins and missions) and the 75-SP1 pistol back; fair play that knows the public cheat tables and trainers by name, looks for cheat tools beside the game and notices values a trainer holds, and a weapon check that reads the guns themselves (report only); the sonar goggles on AMD graphics under Linux; a launcher that tests its connection at each start and says in plain English why it can't reach the network; signing in through a relay over UDP, going online through a relay that no longer fails at random, and tunnels that are replaced within seconds when they go quiet; joining a friend from the overlay with more than 100 friends; six more of the game's own crashes patched, no more "not responding" while the game waits for the other players, and no more crash on quitting. See the [release notes](releases/v0.5.8.md).
- **0.5.7:** beta testing from the launcher, with dedicated servers as the first beta; match hours and stones for testers; fair play without the noise (mods, sprinting and nicknames no longer reported); two little-used relays retired. See the [release notes](releases/v0.5.7.md).
- **0.5.6:** joining a friend's public match or one on the Matches tab without an invitation, Quick match filling matches under way first, in-match chat that can be muted and goes with reports. See the [release notes](releases/v0.5.6.md).
- **0.5.5:** joining a match under way, a queue for a seat, signing in through the relay near you, and joins that keep failing moved to the relay. See the [release notes](releases/v0.5.5.md).
- **0.5.2 to 0.5.4:** fair play, round two (rules and weapons compared between the games in a match), playing where UDP is blocked (through the server on port 443), notices from the admins, starting with Windows, maintenance windows that say so, joins across relays, and no crash at start with Fusion Fix. See the release notes of [0.5.2](releases/v0.5.2.md) and [0.5.4](releases/v0.5.4.md).
- **0.5.0:** one matchmaking server for the whole community network, with relays near the players; fair play (bans that hold for the PC, report-only checks, witness reports, match recordings and replays for the admins, reporting a player from the overlay); the lobby carrying on when its host leaves; the Matches page; a new launcher, the same on Windows, Linux and the Steam Deck. See the [release notes](releases/v0.5.0.md).
- **0.4.7:** a fix for 0.4.6: chat, friend lists and signing in answer straight away again on busy servers. See the [release notes](releases/v0.4.7.md).
- **0.4.6:** [chat](chat.md): Global across the network, your lobby, and friends on any server, in the launcher and the overlay, with who's online on your server. Join a friend's party or public match without an invite; Play SvM and Play Coop straight into the online lobby. Searches no longer hang on a match that has started, four crashes in the game's own code patched, host migrations that give up instead of spinning for ever, and freezes that note where they stuck. Beta features in Settings. The community network moved to `scbl.jdevwebb.net`, ready for failover. See the [release notes](releases/v0.4.6.md).
- **0.4.5:** matches no longer haunt the lists after their host has left, the game says what it crashed on, and two PCs on one home connection can join each other. Names with slurs or hate refused, Steam Input for Steam copies, an overlay that keeps out of the game's window handling, and three new game options from MPW1412 (mouse 1:1, a brighter picture, no automatic climbing). See the [release notes](releases/v0.4.5.md).
- **0.4.4:** what's being played: friends' lines name the mode and map, and each server shows its open matches by mode, map and players, in the launcher and the overlay. The overlay says why a join failed the moment it does (a full, locked or closed room, or whose game has which mod), and searches skip full lobbies. A public match is no longer ended by the server when its host leaves, and a party carries on for everyone in it. Server updates go out in update windows booked ahead.
- **0.4.3:** a security review of the whole network, attacking a copy of it and then real servers, and every finding fixed: caps on the API's and the coordinator's connections and messages, limits on game connections that haven't signed in, a relay that carries only the players the server put together, and a directory that lists a server only where it answers as itself. Tested in real games across two networks, co-op and Spies vs Mercs, relayed and direct, over half-hour matches.
- **0.4.3:** Support in the launcher (the community network's), replies to reports, the overlay's key yours to choose, the 15 minutes of the game's log before a problem, and in the admin UI a **Live** page and how each stay ended.
- **0.4.3:** the server's Docker image signed with each release (`scripts/verify-image.sh`).
- Friends list that keeps up: a friend added mid-session shows in the game's own friends list without a restart (the client tells the game the list changed, as Ubisoft's service did). Confirmed in real games.
- Signed releases: since 0.4.0, every release's checksums carry the release key's signature, and launchers and servers install releases on their own ([Releases and CI](building.md#releases-and-ci)).
- Stats and leaderboards: the server keeps the stats the game writes after each match and mission (Spies vs Mercs per mode, weapon and gadget, medals, ladders, solo and co-op missions), added up as the game's stats configuration says, and answers the game's leaderboards: solo and co-op high scores and best times, Spies vs Mercs total score and the ladders, overall, around you and among your friends. Leaderboards are global: every server sends the stats to the coordinator, which ranks each player once across the network (by their identity), so your stats follow you between servers. Servers answer the game from what the coordinator last sent, and from their own stats while it can't be reached.
- A VPN on the player's PC (Radmin VPN): when the game offers the VPN's address for connecting, the server uses the address the player connected from instead of refusing the game's request.
- Co-op over the relay: missions failed to load when a player was relayed, because the relay dropped the game's largest packets. Confirmed in games with one and with both players relayed, in co-op and Spies vs Mercs.
- Private matches stay private: Find Teammate offered private co-op matches to anyone, friends or not. Public matchmaking still finds public rooms, between friends and strangers alike, direct or relayed.
- Hosts without a router port forward can be invited to: they go through the relay.
- The launcher notes when a VPN sits between you and the server, which adds delay and sends your matches through the relay.
- A third community server, in North America (Beauharnois, Canada).
- Servers refuse outdated clients, and the launcher updates itself when one does (release builds), and checks every 4 hours.
- The admin UI rebuilt with live updates, bandwidth and players reports, and alerts to Discord or Slack.
- A redesigned launcher: guided setup, server news, online friends, and the server list with pings.
