//! What's new: once after the launcher updates, the main changes a player sees, and the
//! fixes they'd notice. Written by hand for each release (the release notes are longer, and
//! have the server side in them too), and built in, so it needs no network.
//!
//! A fresh install isn't shown it: the release is only noted. An install from before this
//! (no release noted yet, but set up with an account) is shown the current release. A player
//! who skipped releases sees the newest in full and the others' headlines. Development
//! builds never show it on their own. The version at the bottom of the side menu opens it
//! again.

use setup::update::Release as Version;

/// A change the player sees.
pub struct Item {
    pub title: &'static str,
    pub text: &'static str,
    /// Only on the community network: badged, and with a way there for a player elsewhere.
    pub community: bool,
}

/// A fix: what works now, and where it mattered.
pub struct Fix {
    pub lead: &'static str,
    pub rest: &'static str,
}

pub struct Release {
    pub version: &'static str,
    /// The players who sent reports from the launcher for this release (thanked at the top).
    pub thanks: &'static [&'static str],
    pub new: &'static [Item],
    pub fixed: &'static [Fix],
}

/// Newest first. A release with nothing a player would notice has no entry.
pub const RELEASES: &[Release] = &[
    Release {
        version: "0.5.10",
        thanks: &["Shimo"],
        new: &[
            Item {
                title: "Three game options come out of Beta",
                text: "Mouse turning the same at any frame rate, no camera shake, and a 10-degree wider field of view are now standard game options in Settings › Game. The update asks about them once; mouse turning is recommended, and the other two stay off unless you choose them. Each takes effect the next time the game starts.",
                community: false,
            },
            Item {
                title: "Fix slow Spy turns at high FPS",
                text: "Thanks to Avraham33333, who wrote the fix. Above 60 FPS, turning can slow down while you walk, crouch or sprint, with a keyboard or controller. It restores normal turning for your own character in the campaign, on the Paladin, in co-op and for Spies in every Spies vs Mercs mode; mercs keep their usual movement. It's off until you choose: the update asks about it, and Settings › Game changes it any time.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Inviting a non-friend into a private Co-op room",
                rest: " on a server open to everyone no longer leaves the guest on \"Trying to join game\": the host can now add the player it was allowed to invite. Blocked players are still refused.",
            },
            Fix {
                lead: "Quitting normally",
                rest: " now tells the server, so it records a normal close and the game's own shutdown is no longer mistaken for a crash.",
            },
            Fix {
                lead: "A co-op Extraction crash",
                rest: " is guarded: a result row's lookup that returns nothing now takes the game's own no-value path instead of reading through it.",
            },
            Fix {
                lead: "The code check on DirectX 9",
                rest: " no longer runs the game out of memory after about two minutes: it reads the game's code in small blocks instead of copying the whole section.",
            },
            Fix {
                lead: "The overlay",
                rest: " no longer ends the game if its window has gone or a frame panics: it skips the rest of that frame and tries again on the next one.",
            },
            Fix {
                lead: "Fair play's check of its own code",
                rest: " no longer reports \"0 bytes changed\", and unlimited ammo the game itself gives a weapon is no longer reported. Another player's character is no longer reported as showing your name.",
            },
            Fix {
                lead: "Fair play after a connection gap",
                rest: " no longer reads an old heartbeat as the add-on's checks having stopped when the server has not heard a game for more than three minutes. A continuous stream with missing heartbeats still reports.",
            },
        ],
    },
    Release {
        version: "0.5.9",
        thanks: &["Cloud"],
        new: &[
            Item {
                title: "Two new game options",
                text: "A holographic sight fix for Spies vs Mercs mercs (the holographic sight and the red dot swap sight models, as the community's fix does), and a quick-drop of the Classic spy's EMP on the whistle key (Spies vs Mercs Classic only). Both are off until you choose: you're asked when this update starts, and Settings › Game changes them any time.",
                community: false,
            },
            Item {
                title: "Fair play without 0.5.8's noise",
                text: "The weapon check reads only your own weapons (0.5.8's reports were all of other players' guns), and health counts as held only when a real hit is put back, not the game's own small rises. 0.5.8's noisy reports aren't counted against anyone. Still report only.",
                community: false,
            },
            Item {
                title: "The relays and your ping to each",
                text: "Settings › Network lists every relay your server offers, with its region and your ping to it, nearest first, and marks the one your game uses. The nearest is still chosen for you at each start; Test again measures them again.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Lobbies that showed full with a seat empty:",
                rest: " a player whose join never got in stayed counted in the match, even while playing in another one. They're taken out now.",
            },
            Fix {
                lead: "Joining players at another relay",
                rest: " works when the launcher picked no relay for you: the game now asks the server for the relays itself.",
            },
            Fix {
                lead: "After a host migration,",
                rest: " players the new host's game had already dropped are no longer put into its match, where every step of theirs was refused.",
            },
            Fix {
                lead: "A public match nobody can get into",
                rest: " is left out of searches and the Matches tab for a while, once players on two networks have failed to join it minutes apart, so searches stop sending you there. It's back as soon as a join works or its host reconnects.",
            },
            Fix {
                lead: "Long chat messages",
                rest: " are no longer drawn over the line below them in the launcher's Chat.",
            },
            Fix {
                lead: "A copy of the game whose files differ by a few bytes",
                rest: " from the versions 5th Echelon knew no longer stops at start: two more builds of version 1.03 are recognised. Start the game with Play in the launcher.",
            },
            Fix {
                lead: "The overlay's pings say what they are:",
                rest: " the header reads relay or server before the number, the Server tab's response time is no longer called a ping, and players in your match show an estimated ping where the relays carry your traffic.",
            },
            Fix {
                lead: "The overlay's Chat badge",
                rest: " no longer counts direct messages you've already read as new each time the game starts.",
            },
            Fix {
                lead: "An invitation that can't be sent",
                rest: " says why in the overlay (the server's answer didn't come, or it refused: too many invitations in a minute) instead of always \"Host or join a match first\".",
            },
            Fix {
                lead: "When your network changes mid-game",
                rest: " (Wi-Fi to a hotspot, a VPN), the overlay tells you the match you were in was lost, so you can host or join again.",
            },
            Fix {
                lead: "The match queue keeps your place:",
                rest: " if the server can't let you in yet when a seat opens, you stay in line and the launcher tries again.",
            },
        ],
    },
    Release {
        version: "0.5.8",
        thanks: &["Iceman", "Major"],
        new: &[
            Item {
                title: "The game's lost content",
                text: "The pre-order, DLC and Uplay-reward items only Ubisoft's servers could hand out are yours: the tactical crossbow, the USP45, G36C, MP5-10, ACS-12 and PP-19, the Upper Echelon, 4E Eclipse and Raven suits, the suit lights, the exclusive skins, and the Dead Coast and Billionaire's Yacht missions. What play gives stays earned.",
                community: false,
            },
            Item {
                title: "The 75-SP1 pistol is back",
                text: "The game has the whole weapon, but only its demo ever listed it. It's now among Sam's 4E pistols and the spies', after the USP45 and unlocked with it, read from your own game files. The spies' one fires at the USP45's rate, as the game's data never gave it one.",
                community: false,
            },
            Item {
                title: "Fair play knows the cheats by name",
                text: "The public cheat tables and trainers are recognised by what they change, and while Blacklist runs the game looks for known cheat tools beside it, telling the admins only the names of those it finds, never a list of your programs. Ammo, health or an execute meter a trainer holds is noticed too. Still report only.",
                community: false,
            },
            Item {
                title: "Sonar goggles on AMD graphics under Linux",
                text: "On DirectX 11 under Proton the spies' sonar could be a flat white screen. The checklist now gives the line to paste into Steam's launch options, and Settings › Game shows it with Copy.",
                community: false,
            },
            Item {
                title: "A network that can't be reached says why",
                text: "The launcher tests its connection every time it starts, and when it can't get through it says what's in the way and what to do: a DNS that blocks the name, something answering in the server's place, a wrong PC clock, or a provider cutting the connection. The sign-in message and the log give the cause too.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Joining a friend from the overlay",
                rest: " works with more than 100 friends: the game said \"host has changed\" and never got in, while joining by search worked.",
            },
            Fix {
                lead: "Going online through a relay",
                rest: " no longer fails at random: a game that signs in through its relay sometimes sat at the start for a minute, then went on without online play.",
            },
            Fix {
                lead: "Matches hosted through a relay's tunnel",
                rest: " hold up better: the tunnel goes over UDP where it can, so there's no HTTPS connection for a carrier to cut, and one that goes quiet is replaced within seconds.",
            },
            Fix {
                lead: "The game no longer shows as \"not responding\"",
                rest: " while it waits for the other players' games, at co-op checkpoints and at the start of a Spies vs Mercs round.",
            },
            Fix {
                lead: "Three more crashes in the game's own code",
                rest: " are patched: a hit from something the game had lost track of, a noise reaching a computer-controlled character with nothing controlling it, and asking what a player holds when they hold nothing.",
            },
            Fix {
                lead: "Three more crashes in co-op",
                rest: " are patched: an AI group with an empty member, a player joining a mission already under way, and a character whose zone can't be found.",
            },
            Fix {
                lead: "Quitting the game",
                rest: " no longer ends now and then in a crash or a hang at the last moment.",
            },
            Fix {
                lead: "A crash at start in the game's audio,",
                rest: " set off by 0.5.6's own audio crash fix as it went in, is gone.",
            },
            Fix {
                lead: "FusionMod",
                rest: ", Fusion Fix's older releases, no longer crashes at start: 5th Echelon's changes wait for it, as they do for Fusion Fix.",
            },
        ],
    },
    Release {
        version: "0.5.7",
        thanks: &[],
        new: &[
            Item {
                title: "Dedicated servers, in beta",
                text: "The first beta puts Spies vs Mercs matches on servers instead of a player's PC: no host advantage, no host migration, and every hit refereed by the server. Ask to join from the Play screen or Settings › Beta testing.",
                community: true,
            },
            Item {
                title: "Test what's coming",
                text: "When a beta is taking testers, the Play screen says so: Ask to join opens the form in Settings › Beta testing, and a dot on Settings tells you when you're answered. Once you're in, beta mode plays the beta's build on its own test server and puts your normal files back when you turn it off.",
                community: true,
            },
            Item {
                title: "Match hours and stones, for beta testers",
                text: "The servers now count your hours in matches of two players or more. Beta testers see them in the beta's lobby lists, with a stone for how far each player has come: Quartz, then Amethyst at 10 hours, up to Diamond at 1000.",
                community: true,
            },
            Item {
                title: "Fair play without the noise",
                text: "Mods that load with the game are no longer counted as cheating, sprinting isn't taken for speeding, and another player's nickname isn't taken for yours. All checks are still report only.",
                community: false,
            },
            Item {
                title: "Two relays retired",
                text: "Few players were using Silicon Valley and Sydney. Players on the US West Coast now play through Beauharnois, and players in Oceania through Singapore, picked by the launcher's pings as before.",
                community: true,
            },
            Item {
                title: "Match data kept for fair play",
                text: "Match data, including replays and play time, is kept only for fair play reviews and to improve the network, and deleted when no longer needed: the admins review it every three months. Ask through Support to have your account and its data deleted.",
                community: true,
            },
        ],
        fixed: &[
            Fix {
                lead: "An outdated launcher",
                rest: " turned away by a server now installs the update straight away, instead of only showing a banner.",
            },
            Fix {
                lead: "The overlay",
                rest: " draws dashes, curly quotes and arrows: \"Settings › Beta testing\" showed as \"Settings ? Beta testing\".",
            },
            Fix {
                lead: "Every player in a match is named",
                rest: " in recordings and fair-play notes: a character whose game hadn't been given a player number was left out.",
            },
        ],
    },
    Release {
        version: "0.5.6",
        thanks: &["Tea_bag", "TrustInDemon", "Glacio1", "Cloud", "CoolPeaceMaker", "GhostReacher"],
        new: &[
            Item {
                title: "Join without an invitation",
                text: "Join on a friend in a public match, or on a match in the Matches tab, takes you straight in, even when its round is under way. The host no longer has to send you an invitation.",
                community: false,
            },
            Item {
                title: "Quick match fills matches first",
                text: "Quick match offers matches under way with a free seat before lobbies still waiting for players, nearest first, so a short-handed match fills up. A match raised past its mode's size comes after the lobbies.",
                community: false,
            },
            Item {
                title: "Mute in-match chat",
                text: "The overlay's Match tab mutes a player's in-match chat for the rest of the match, players you've blocked are never shown, and Settings › Game sets the chat to everyone, your team only, or off.",
                community: false,
            },
            Item {
                title: "Reports carry the chat",
                text: "Reporting a player from the overlay now sends the admins that player's in-match chat lines your game showed, so you don't need a screenshot.",
                community: false,
            },
            Item {
                title: "Matches kept for reviews",
                text: "Match recordings are kept 30 days for the admins to review reported matches. ReplayUpload = false in uplay.toml keeps them on your PC.",
                community: true,
            },
        ],
        fixed: &[
            Fix {
                lead: "The intro videos",
                rest: " are skipped on every start, not only with the quick start: some games stood still for 10 seconds or more while they played.",
            },
            Fix {
                lead: "A Join that's refused",
                rest: " (a full or private match) no longer starts the game for nothing: the launcher asks first.",
            },
            Fix {
                lead: "Customize Gear after a match",
                rest: " no longer crashes the game, and after a quick start it offers the Spy and Merc characters, not the campaign's loadout.",
            },
            Fix {
                lead: "In co-op with more than two players,",
                rest: " a crash when a player joined, left or was removed (a character's ragdoll) is stopped.",
            },
            Fix {
                lead: "Two PCs behind one router",
                rest: " whose home network doesn't carry the game now meet through the relay instead of failing every join.",
            },
            Fix {
                lead: "Restarting the game with a join pending",
                rest: " no longer counts as a failed join or takes you out of that match.",
            },
            Fix {
                lead: "When your connection to the server keeps being cut,",
                rest: " the overlay says so, and the game stops signing in again every few seconds.",
            },
            Fix {
                lead: "Alt+Enter on DirectX 9",
                rest: " tells you once that the graphics driver can freeze the game for a minute or more while it switches.",
            },
            Fix {
                lead: "In a match past its mode's size,",
                rest: " every player is told once that games crash more often above it.",
            },
        ],
    },
    Release {
        version: "0.5.5",
        thanks: &["Major", "Mumu", "Glacio1", "TheFlash24AM"],
        new: &[
            Item {
                title: "Join a match under way",
                text: "Quick match, Join and the Matches tab now take you into a match whose round has started: you join mid-round, on a team. The Matches tab shows such a match as Under way.",
                community: false,
            },
            Item {
                title: "The queue waits for a seat",
                text: "A full match offers Join when a seat opens: you're in line, the game starts if it isn't running, and you join by yourself when a seat is yours.",
                community: false,
            },
            Item {
                title: "Signing in through the relay near you",
                text: "If your connection to the server keeps losing its answers, or the server doesn't answer from where you are, the game signs in through the relay near you instead, and tells you. Settings › Network › Always sign in through the relay near you turns it on for every network.",
                community: true,
            },
            Item {
                title: "Joins that keep failing go through the relay",
                text: "If your joins into a host others get into keep failing, or your router forwards a different port from the one the game uses, your games move to the relay, and stay there on that network for a week.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "On Linux (Steam/Proton),",
                rest: " the title screen and the SMI table no longer show green textures with purple stripes.",
            },
            Fix {
                lead: "When a maintenance window closes the server,",
                rest: " Play is blocked at once, instead of letting the game start and be refused.",
            },
            Fix {
                lead: "Playing through HTTPS,",
                rest: " your ping to the relay now shows in the overlay.",
            },
            Fix {
                lead: "With the quick start on DirectX 9,",
                rest: " keys pressed while it gets you into the lobby no longer go on in the menus afterwards (starting a quick match, leaving it, and searching again).",
            },
            Fix {
                lead: "When the client can't be installed,",
                rest: " the launcher says it's the game only when the game is running; otherwise it says what else may hold the file.",
            },
        ],
    },
    Release {
        version: "0.5.4",
        thanks: &[],
        new: &[
            Item {
                title: "Joining a host on another relay",
                text: "Joining a host who plays on another relay (from Europe into a lobby in the Americas, say) no longer fails when that host's router forwards the game's port: the server tells your relay where the host is, so your game's first packets get through.",
                community: false,
            },
            Item {
                title: "A lobby nobody can get into goes through the server",
                text: "On a quiet night, when three players in half an hour can't get into a host's match and nobody has, that host's games move to the server's relay, so the next player gets in.",
                community: false,
            },
        ],
        fixed: &[Fix {
            lead: "With Fusion Fix installed,",
            rest: " the game no longer crashes a few seconds after it starts from Play SvM, Play Co-op or Join, or with the mouse turning beta on: Fusion Fix makes its changes first, then 5th Echelon's go in.",
        }],
    },
    Release {
        version: "0.5.2",
        thanks: &["Iceman", "KazakhBro", "Glacio1", "Gex"],
        new: &[
            Item {
                title: "Joins that keep failing go through the server",
                text: "If your router says it forwards the game's port but nothing gets in, the server now notices within seconds and sends your matches through its relay. If your joins keep failing with different hosts, your games move to the relay for the session, and the overlay says so. If Windows Firewall keeps the game out, the connection test (Settings › Network) says so, and Allow the game lets it in.",
                community: false,
            },
            Item {
                title: "The launcher learns each network",
                text: "On Automatic, the launcher checks each network you play on (the first time, then weekly, or Settings › Network › Check this network) and remembers whether other players reach you directly. Where they can't, your games start on the relay at once. It stays on your PC.",
                community: false,
            },
            Item {
                title: "Play where the game's traffic is blocked",
                text: "On a network that blocks the game's traffic (some mobile data), the launcher sends it through the server over HTTPS instead, and tells you. Slower than usual, so only when nothing else works. Settings › Network › Always go through HTTPS turns it on for a connection that loses most of it.",
                community: false,
            },
            Item {
                title: "Notices from the admins",
                text: "When something's wrong across the network (or a fix is on its way), a notice above Play says the admins know, within a minute of their posting it, and the overlay shows it once if you're in a match. Close hides it until it's changed.",
                community: true,
            },
            Item {
                title: "Closed for maintenance, said plainly",
                text: "When the servers are closed for maintenance the launcher says until when, in your time, and signs in again every minute. Support still works. The overlay warns you in the last ten minutes.",
                community: false,
            },
            Item {
                title: "Rules and weapons compared between games",
                text: "Every game in a match now reads the match's rules and the stats of each weapon. One that differs from the host's was edited, and the admins see it. Your game also checks your own character for cheat switches (god mode, invisibility, unlimited inventory and the like). Report only, as before.",
                community: false,
            },
            Item {
                title: "Start with Windows",
                text: "Settings › Display › Starting: the launcher starts when you sign in to Windows, so friends and invitations reach you: minimised, or in the tray until you click its icon.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Play SvM and Play Coop",
                rest: " no longer start a search of their own when you press Enter or A during the start, no longer pick a menu entry with your first key, and stop the title music when you reach the lobby.",
            },
            Fix {
                lead: "Invitations you didn't accept",
                rest: " no longer put your quick match into the inviter's lobby, even after New match.",
            },
            Fix {
                lead: "A search where every match is under way",
                rest: " says so in the overlay, instead of searching on.",
            },
            Fix {
                lead: "A crash on Silo",
                rest: " while the game loaded part of the map in the background (DirectX 9 and 11).",
            },
            Fix {
                lead: "Still set up on eu1",
                rest: " (or another of the community's old servers): the launcher moves you to the network's server at start instead of saying it can't connect.",
            },
            Fix {
                lead: "Two PCs behind one router",
                rest: " can both play on the same relay: the second one's port forwarding no longer collides with the first's traffic, and where the router lets nothing through, its game goes over HTTPS by itself.",
            },
            Fix {
                lead: "The connection test",
                rest: " also names a VPN adapter that may carry your matches and another program holding the game's match port, and no longer fails its sign-in for a player who hasn't played that day.",
            },
            Fix {
                lead: "Long answers from the server",
                rest: " are numbered as the game expects (some went out backwards, which a game drops).",
            },
        ],
    },
    // 0.5.0 and its hotfix in one: most players go straight from 0.4.7 to 0.5.1 (0.5.0 was out
    // one night), so they see all of 0.5.0 here, with 0.5.1's fix first.
    Release {
        version: "0.5.1",
        thanks: &["Tea_bag", "Cloud", "Ghost_Leader", "curryman", "omar", "Agent1", "EitherBat2025", "Gex", "Ronis", "Sem", "Sokolev", "mpw", "Jester"],
        new: &[
            Item {
                title: "The ping you see is your relay's",
                text: "The server menu and the overlay's header show the round trip to the relay near you that the game plays through, not to the matchmaking server everyone signs in to. The overlay's Server page shows both.",
                community: true,
            },
            Item {
                title: "One server for everyone",
                text: "The community network is now one server everyone signs in to (in Beauharnois, Canada), so every search finds players from every region. Your game plays through the relay nearest you: Falkenstein, Beauharnois, Silicon Valley, Santiago, Singapore or Sydney, picked by the launcher's pings. Your account, name, friends and stats came with you, and the launcher moved you over by itself.",
                community: true,
            },
            Item {
                title: "A new look",
                text: "A new launcher, the same on Windows, Linux and the Steam Deck, in a dark or a light look (Settings › Display, or the title bar's button): the Play button says whether you're ready and why not (and is the fix when something needs one), and every page is easier to read and to use with a keyboard. The overlay in the game takes the same look.",
                community: false,
            },
            Item {
                title: "The lobby carries on when its host leaves",
                text: "When the host of a public match's lobby leaves, one of the other players takes it over and everyone stays together, instead of each landing back in their own lobby. A party's leader invited into a friend's private match brings along the members who are the host's friends, and the party comes back together after it. Part of every game, on DirectX 9 and 11; thanks to mpw, who wrote it.",
                community: false,
            },
            Item {
                title: "Matches",
                text: "A tab of its own: every public match on your server, who's in it (the host, parties, your friends, the sides once a round runs), what it's doing and its settings. Join one, or have the launcher tell you when a seat opens; New match starts one of your own whatever is open. Quick match leaves out matches with someone you've blocked. The overlay's Match tab does the same.",
                community: false,
            },
            Item {
                title: "Chat, redrawn",
                text: "The rooms across the top (Global, Lobby, then each friend you're writing to), a sender's lines together, and what you can do to a line as words when you point at it; Lobby says who joined and left, and tags lines typed in the game. The overlay's Chat tab looks the same.",
                community: true,
            },
            Item {
                title: "Friends and blocked players",
                text: "One Friends page for friends, requests and blocked players, with the same in the overlay's menus, each asking before it does something you can't undo.",
                community: false,
            },
            Item {
                title: "Report a player",
                text: "The overlay's Match tab lists who's in your match and who you played with lately: Report sends the admins what happened, with the match.",
                community: false,
            },
            Item {
                title: "The overlay without a mouse",
                text: "With the keyboard (the arrows, Enter) or a controller: View + Menu opens and closes it, the d-pad moves, A presses, B goes back, LB and RB change tabs. The game sees the controller at rest while it's open.",
                community: false,
            },
            Item {
                title: "Match recordings",
                text: "Your game records each match (where everyone was, faced and shot) in the game folder's replays, and sends it to your server, which keeps it 30 days for the admins to watch when a match is reported. ReplayRecording = false in uplay.toml turns it off, ReplayUpload = false keeps them on your PC.",
                community: false,
            },
            Item {
                title: "Fair play",
                text: "The game checks that its clocks run at real time and its code is as it shipped, signs in with one-way hashes of its own files (the first time, Play waits a few seconds on Checking game files), and watches for players moving faster than the game allows: report only, for the admins to look at. Bans hold for the PC, not just the account. Settings › Feedback says what's checked and sent.",
                community: true,
            },
            Item {
                title: "Without Ubisoft Connect",
                text: "The game now starts without opening Ubisoft Connect on Windows, as it does on Linux; saves and achievements work as before. Ubisoft's own overlay is what you lose: Settings › Game › Start without Ubisoft Connect turns it back on.",
                community: false,
            },
            Item {
                title: "Linux",
                text: "Brighten the picture works under Proton, through vkBasalt (its 32-bit layer needed), and Proton prefixes made outside Steam (Lutris, Heroic) start with umu-run in their own Proton instead of the system's Wine. Thanks to mpw. The classic look gets a Friends window too (Manage friends).",
                community: false,
            },
            Item {
                title: "Which DirectX it ran with",
                text: "Settings › Game shows the DirectX the game last ran with under Renderer, and says why when it isn't the one you picked.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Chat in the overlay shows the newest messages",
                rest: " and scrolls with the mouse wheel: it could look stuck hours back, with the newest message cut off.",
            },
            Fix {
                lead: "Typing scbl.jdevwebb.net finds the community network",
                rest: " on the Servers page and in Setup, instead of saying it isn't a network of servers.",
            },
            Fix {
                lead: "Play waits until the game is ready",
                rest: ", with a spinner, instead of starting it while the launcher is still checking.",
            },
            Fix {
                lead: "Rubberbanding, hits not landing and joins timing out in long sessions",
                rest: ": a crash fix in 0.4.6 dropped the game's notes of which packets had arrived once it used more than 2 GB of memory, and wrote a log line for each. Both are fixed.",
            },
            Fix {
                lead: "Crashes fixed",
                rest: ": when a spy destroyed tagging devices with EMP or the overcharge suit, on the way back to the lobby after a match (most often after Play SvM), when a player's navigation was disrupted while holding no item, in co-op a minute or two after a mission ended, and on Customize Gear or loading the hub.",
            },
            Fix {
                lead: "A join that can't work says why",
                rest: ": when your game can't sign up with the server's relay (a VPN or firewall usually stops it), it tells you once, and a join that fails for it says so instead of \"try again\".",
            },
            Fix {
                lead: "Lobby chat after joining from a search",
                rest: " reaches the match you're in, not a party of your own.",
            },
            Fix {
                lead: "Chat in a match reaches every player",
                rest: ": the game sent a player's lines to the host only; the host now passes them on, team chat to the team. Thanks to mpw, who wrote it.",
            },
            Fix {
                lead: "A game started again is let in straight away",
                rest: ", instead of waiting up to a minute for its old connection to the server to time out.",
            },
            Fix {
                lead: "Sign-ins are tried again only when it can help",
                rest: ": a server out of reach after a growing wait, wrong details three times then not for 30 minutes, an outdated launcher not until it's updated.",
            },
            Fix {
                lead: "An outdated game says how to update",
                rest: ": started from Steam or Ubisoft Connect it keeps its old add-on, so Play in the launcher once.",
            },
            Fix {
                lead: "A game that closed at start (0xC0000142)",
                rest: " when Ubisoft's loader DLL couldn't be read starts again.",
            },
            Fix {
                lead: "Searches skip matches whose round has started",
                rest: ", as the host's game now tells the server.",
            },
            Fix {
                lead: "Esc that stops Play SvM or Play Coop finding your match",
                rest: " is the game's again straight after, and never closes the game at its title screen.",
            },
        ],
    },
    Release {
        version: "0.4.6",
        thanks: &[
            "Matt",
            "LocoDonut",
            "ThisMouseIsAss",
            "Drax333",
            "Aless",
            "passiverat",
            "Tea_bag",
            "Pa3cio",
            "PsykoGun",
            "JeezyWeezy",
            "luke",
            "RAZA",
            "BEEG",
        ],
        new: &[
            Item {
                title: "Chat",
                text: "Global, your lobby, and messages with friends on any server: the Chat page here and the overlay's Chat tab, with pop-ups in the game as Settings › Notifications says. No links but Discord invites, slurs masked; the admins can read messages and act on reports.",
                community: true,
            },
            Item {
                title: "Join a friend",
                text: "Join beside a friend, on the Friends card or in the overlay, takes you into their party or public match without waiting for an invite, and starts the game first if it isn't running. A private match still needs an invite. Thanks to mpw, who wrote it.",
                community: false,
            },
            Item {
                title: "Play SvM and Play Coop",
                text: "The arrow beside Play starts the game straight into the Spies vs Mercs or Co-op online lobby: no intro videos, no title screen. Thanks to mpw, who wrote it.",
                community: false,
            },
            Item {
                title: "Who's online",
                text: "Online now on the Friends card: who else is on your server, with Add friend, Invite and Block. The overlay's Find players shows them too.",
                community: false,
            },
            Item {
                title: "Lobbies past their mode's size",
                text: "Raising Most players past the mode's size (8 for Blacklist, 4 for Classic, 2 for co-op) can crash or freeze some players' games: the overlay says so, and Playing now shows \"9/10 (made for 8)\".",
                community: false,
            },
            Item {
                title: "Searches say what else is open",
                text: "A search that finds nothing while someone hosts another Spies vs Mercs mode says so, and which.",
                community: false,
            },
            Item {
                title: "Beta features",
                text: "Settings › Game › Beta features: fixes still being tried, off unless you turn them on. The first makes the mouse turn the same at any frame rate. While one is on, the game's log goes to the server's admins after each game.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Searches no longer hang on a match that has started",
                rest: ": they find an open one, or host a lobby the next player joins.",
            },
            Fix {
                lead: "Four crashes in the game's own code are patched",
                rest: ": big Spies vs Mercs lobbies, leaving a match, unplugging a headset, and its network code.",
            },
            Fix {
                lead: "A host migration that never ends leaves the match",
                rest: " after 15 seconds, instead of spinning until you restart.",
            },
            Fix {
                lead: "Freezes leave a note",
                rest: " in the game's log of where it stuck, and the launcher asks how it went.",
            },
            Fix {
                lead: "The overlay starts on more PCs",
                rest: ", where DirectX 11 refused it before; and if it still can't, the game runs on without it.",
            },
            Fix {
                lead: "Steam's -offline is caught",
                rest: ": the checklist warns when Steam's launch options keep the game offline.",
            },
            Fix {
                lead: "A missing add-on is put back",
                rest: ": when antivirus software takes 5th Echelon's DLL, the checklist says so and Play restores it.",
            },
            Fix {
                lead: "Internet play on game builds identified long ago",
                rest: ": the game finds what it needs when it starts.",
            },
        ],
    },
    Release {
        version: "0.4.5",
        thanks: &["Alessenchaleur", "Tea_bag", "PsykoGun", "RAZA"],
        new: &[
            Item {
                title: "New game options",
                text: "Mouse moves 1:1 (no negative mouse acceleration; recommended), Brighten the picture and No automatic climbing. You choose them when this update starts; Settings › Game changes them any time.",
                community: false,
            },
            Item {
                title: "No slurs or hate in names",
                text: "Names that break the rules are refused, and players who already have one are asked to choose another before they play.",
                community: false,
            },
            Item {
            title: "Steam Input for Steam copies",
            text: "Settings › Start the game through Steam, for a Steam copy on Windows: Steam then applies your controller settings, which it does only for games it starts. Off by default.",
            community: false,
        }],
        fixed: &[
            Fix {
                lead: "Players who join a match are counted in it",
                rest: ", so searches no longer offer it when it's full.",
            },
            Fix {
                lead: "No more ghost matches in the lists",
                rest: " after a host leaves: the match the others carried on from no longer stays listed.",
            },
            Fix {
                lead: "Reports keep what went wrong",
                rest: ": the game's log no longer fills with the overlay's errors while the game is minimised, and keeps the run that crashed.",
            },
            Fix {
                lead: "The overlay keeps out of the game's window handling",
                rest: ": Alt no longer opens the window's menu with the panel open.",
            },
            Fix {
                lead: "The overlay stays on screen on DirectX 9",
                rest: ", on big screens too, instead of vanishing while it holds your keys.",
            },
            Fix {
                lead: "Two PCs on one home connection can join each other",
                rest: ": each game is given its own address, not its housemate's.",
            },
            Fix {
                lead: "A join refused for different mods says so",
                rest: ", and whose game has them, whatever the game reported.",
            },
            Fix {
                lead: "Play works for a game set to run as administrator",
                rest: ": Windows asks, and the game starts.",
            },
        ],
    },
    Release {
        version: "0.4.4",
        thanks: &["FANTOMAS", "d15_HB", "Oni", "PlaySkill", "ijsman", "Renegade", "nano_machine", "Ghost_Leader"],
        new: &[
            Item {
                title: "See what's being played",
                text: "Friends show their mode and map (SvM Classic · Virus Vault), and each server its open matches by mode, map and players: under Playing now on the Friends card, in the server list, and in the overlay.",
                community: false,
            },
            Item {
                title: "Know why a join failed, straight away",
                text: "A full lobby, a locked or closed one, or game data that differ: the overlay says which the moment it happens, and whose game has the mod. What it explained, the launcher doesn't ask you to report.",
                community: false,
            },
            Item {
                title: "Mods that hide lobbies",
                text: "The game only shows lobbies with the same game data as yours. When a search finds nothing because of that, the overlay tells you.",
                community: false,
            },
            Item {
                title: "Server updates, announced ahead",
                text: "Servers update in windows booked days ahead: the launcher says when (\"Server update today, 8:00 pm\") and that it's down for about two minutes, and the game warns you 10 minutes before.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "Searches skip full lobbies",
                rest: ", and an invitation doesn't put you into one.",
            },
            Fix {
                lead: "Parties carry on when their host leaves",
                rest: ", for everyone in them, and the server no longer ends a public match its host left.",
            },
            Fix {
                lead: "The overlay lets go when you alt-tab",
                rest: ", instead of keeping the mouse and keys until you press its key again.",
            },
            Fix {
                lead: "Joining through the relay connects at once",
                rest: ", without waiting for the server.",
            },
            Fix {
                lead: "A party member's invitations lead to their party",
                rest: ", when the host is their friend.",
            },
            Fix {
                lead: "\"Too many failed logins\" only after wrong passwords",
                rest: ", not after sign-ins that worked.",
            },
        ],
    },
    Release {
        version: "0.4.3",
        thanks: &["Oni", "PlaySkill", "Icky", "tacit_danger", "SirCooms", "Daramos", "Renegade"],
        new: &[
            Item {
                title: "Support, in the launcher",
                text: "Write to the admins from the new Support page, with your logs if you like. Their answer shows there, and the game tells you when one comes.",
                community: true,
            },
            Item {
                title: "Replies to your reports",
                text: "The admins can answer a report you sent. See it under Settings › Feedback › Your reports.",
                community: false,
            },
            Item {
                title: "Choose the overlay's key",
                text: "F5 does nothing on most laptops unless you hold Fn. Pick another key in Settings › Game.",
                community: false,
            },
            Item {
                title: "The 15 minutes before a problem",
                text: "When the server sees a problem in your game, it can ask for the 15 minutes of the game's log before it, at most once an hour, never the whole log. Settings › Feedback turns it off with the diagnostics.",
                community: false,
            },
        ],
        fixed: &[
            Fix {
                lead: "No false \"Other players can't reach you\"",
                rest: " when you're back in the menus.",
            },
            Fix {
                lead: "Relayed matches keep their connection",
                rest: " on mobile and shared connections.",
            },
            Fix {
                lead: "Reports aren't lost",
                rest: " when you close the launcher too soon.",
            },
            Fix {
                lead: "The overlay's key works only in the game",
                rest: ", not in a browser in front of it.",
            },
            Fix {
                lead: "Signing in holds",
                rest: " when many players start at once.",
            },
            Fix {
                lead: "The relay carries only your game's players",
                rest: ": nobody else can reach you through it.",
            },
        ],
    },
    Release {
    version: "0.4.2",
    thanks: &[],
    new: &[
        Item {
            title: "Pick a server from the Play screen",
            text: "The server card lists the community servers with your ping. One click switches, with your name and friends.",
            community: true,
        },
        Item {
            title: "Know when your server goes down",
            text: "For an update or booked maintenance, a notice under Play says when, in your time zone, and offers a server that's up. The game warns you 10 minutes before.",
            community: false,
        },
        Item {
            title: "Know when other players can't reach you",
            text: "If the server stops hearing from your game, the overlay says so, with what to do. F5 shows your ping to the server.",
            community: false,
        },
        Item {
            title: "Your account is made for you",
            text: "On a community server you haven't played on, with the name you use everywhere.",
            community: true,
        },
        Item {
            title: "The roadmap, and your ideas",
            text: "See what's coming under Roadmap, and send a suggestion. The admins' answer shows there too.",
            community: true,
        },
        Item {
            title: "One bar for everything that takes a while",
            text: "Switching servers, installing, updates and reports show along the bottom. Anything that fails stays, with Try again.",
            community: false,
        },
    ],
    fixed: &[
        Fix {
            lead: "Reports with logs get through",
            rest: ", even from far away.",
        },
        Fix {
            lead: "The overlay's mouse works",
            rest: " outside the SMI map (F5).",
        },
        Fix {
            lead: "You can still find a server",
            rest: " when the server list is down.",
        },
        Fix {
            lead: "Bans and sign-in limits say why",
            rest: ", not \"Error when sending request\".",
        },
        Fix {
            lead: "No dead lobbies after a drop",
            rest: ": friends see only the lobby your game is in now.",
        },
        Fix {
            lead: "Faraway servers get longer to answer",
            rest: ", instead of a port error.",
        },
    ],
    },
];

/// Older releases shown under the newest, for a player who skipped some.
pub const OLDER_SHOWN: usize = 2;
/// Headlines shown for each of them.
pub const OLDER_HEADLINES: usize = 3;

/// What to do on start: the releases to show (newest first), and whether to note the
/// running release as seen without showing anything.
#[derive(Debug, PartialEq)]
pub enum Start {
    Show(Vec<&'static str>),
    Note,
    Nothing,
}

/// `seen`: the release last shown or noted, if any; `set_up`: the game has an account (so
/// this isn't a fresh install).
pub fn on_start(releases: &'static [Release], seen: Option<&str>, current: &str, set_up: bool) -> Start {
    let Some(current) = Version::parse(current) else { return Start::Nothing };
    if current.pre.is_some() {
        return Start::Nothing;
    }
    let seen = match seen.and_then(Version::parse) {
        Some(seen) => seen,
        // Installed before releases were noted: the current one only.
        None if set_up => Version { numbers: (0, 0, 0), pre: None },
        None => return Start::Note,
    };
    if !current.newer_than(&seen) {
        return Start::Nothing;
    }
    let mut due = releases
        .iter()
        .filter(|r| Version::parse(r.version).is_some_and(|v| v.newer_than(&seen) && !v.newer_than(&current)));
    let Some(newest) = due.next() else { return Start::Note };
    let skipped = seen.numbers != (0, 0, 0);
    let mut show = vec![newest.version];
    if skipped {
        show.extend(due.take(OLDER_SHOWN).map(|r| r.version));
    }
    Start::Show(show)
}

pub fn release(version: &str) -> Option<&'static Release> {
    RELEASES.iter().find(|r| r.version == version)
}

/// What the player asked for in the window.
pub enum Action {
    /// Back to the community network, for a community-only change.
    UseCommunityNetwork,
}

#[derive(Default)]
pub struct WhatsNew {
    /// Whether the start was dealt with (once a game is open).
    started: bool,
    /// The releases shown, newest first.
    open: Vec<&'static Release>,
    /// The release updated from, and to (this launcher's).
    from: Option<String>,
    to: String,
    /// Noted as seen when it closes: shown on start, not opened again by the player.
    note: bool,
}

impl WhatsNew {
    /// Decides once, when the game is open, whether to show what's new.
    pub fn start(&mut self, game: Option<&crate::prefs::Game>) {
        let Some(game) = game else { return };
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        let seen = crate::prefs::Prefs::whats_new_seen();
        let current = env!("FE_RELEASE");
        match on_start(RELEASES, seen.as_deref(), current, !game.cfg.profiles.is_empty()) {
            Start::Show(versions) => {
                self.open = versions.into_iter().filter_map(release).collect();
                self.from = seen;
                self.to = current.to_string();
                self.note = true;
            }
            Start::Note => crate::prefs::Prefs::set_whats_new_seen(&current),
            Start::Nothing => {}
        }
    }

    /// Opens it again for this launcher's release (the version in the side menu), or
    /// says there's nothing to show.
    pub fn reopen(&mut self) -> bool {
        let version = env!("FE_RELEASE").split('-').next().unwrap_or_default();
        self.open = release(version).into_iter().collect();
        self.from = None;
        self.to = version.to_string();
        self.note = false;
        !self.open.is_empty()
    }
}

/// "A", "A and B", "A, B and C".
pub fn and_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: Item = Item {
        title: "A",
        text: "a",
        community: false,
    };
    static TEST: &[Release] = &[
        Release {
            version: "0.4.4",
            thanks: &[],
            new: &[ITEM],
            fixed: &[],
        },
        Release {
            version: "0.4.3",
            thanks: &[],
            new: &[ITEM],
            fixed: &[],
        },
        Release {
            version: "0.4.1",
            thanks: &[],
            new: &[ITEM],
            fixed: &[],
        },
        Release {
            version: "0.4.0",
            thanks: &[],
            new: &[ITEM],
            fixed: &[],
        },
    ];

    #[test]
    fn once_after_an_update() {
        assert_eq!(on_start(TEST, Some("0.4.3"), "0.4.4", true), Start::Show(vec!["0.4.4"]));
        // Seen already, or not newer.
        assert_eq!(on_start(TEST, Some("0.4.4"), "0.4.4", true), Start::Nothing);
        assert_eq!(on_start(TEST, Some("0.5.0"), "0.4.4", true), Start::Nothing);
    }

    #[test]
    fn names_read_as_a_list() {
        assert_eq!(and_list(&[]), "");
        assert_eq!(and_list(&["Oni"]), "Oni");
        assert_eq!(and_list(&["Oni", "Icky"]), "Oni and Icky");
        assert_eq!(and_list(&["Oni", "PlaySkill", "Icky"]), "Oni, PlaySkill and Icky");
    }

    #[test]
    fn a_fresh_install_only_notes_the_release() {
        assert_eq!(on_start(TEST, None, "0.4.4", false), Start::Note);
    }

    #[test]
    fn an_install_from_before_sees_the_current_release_only() {
        assert_eq!(on_start(TEST, None, "0.4.4", true), Start::Show(vec!["0.4.4"]));
    }

    #[test]
    fn skipped_releases_follow_the_newest_up_to_two() {
        assert_eq!(on_start(TEST, Some("0.4.1"), "0.4.4", true), Start::Show(vec!["0.4.4", "0.4.3"]));
        assert_eq!(on_start(TEST, Some("0.3.9"), "0.4.4", true), Start::Show(vec!["0.4.4", "0.4.3", "0.4.1"]));
    }

    #[test]
    fn a_release_without_an_entry_is_noted_and_the_last_one_with_one_is_shown() {
        // 0.4.2 has none: an update to it shows nothing new, only notes it.
        assert_eq!(on_start(TEST, Some("0.4.1"), "0.4.2", true), Start::Note);
        // Skipped past it: the newest with an entry, not newer than this launcher.
        assert_eq!(on_start(TEST, Some("0.4.0"), "0.4.3", true), Start::Show(vec!["0.4.3", "0.4.1"]));
    }

    #[test]
    fn development_builds_never_show_it() {
        assert_eq!(on_start(TEST, Some("0.4.1"), "0.4.4-dev", true), Start::Nothing);
        assert_eq!(on_start(TEST, None, "0.4.4-dev", false), Start::Nothing);
    }

    #[test]
    fn every_release_parses_and_they_are_newest_first() {
        let versions: Vec<Version> = RELEASES.iter().map(|r| Version::parse(r.version).expect(r.version)).collect();
        assert!(versions.iter().all(|v| v.pre.is_none()));
        assert!(versions.windows(2).all(|w| w[0].newer_than(&w[1])));
        assert!(RELEASES.iter().all(|r| !r.new.is_empty()));
    }
}
