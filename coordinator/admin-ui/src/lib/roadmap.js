// The roadmap page's own pieces: the project's roadmap for this release, what bringing a
// network's up to it changes, and how statuses are coloured.

export const LANE_IDS = ['shipping', 'next', 'later', 'requested'];
export const PROMOTE_LANES = [['requested', 'Requested'], ['next', 'Next'], ['later', 'Later']];
export const AREAS = ['Launcher', 'Overlay', 'Server', 'Admin', 'Network'];
export const SUGGESTION_STATUSES = [['new', 'New'], ['planned', 'Planned'], ['done', 'Done'], ['declined', 'Declined']];
/** Statuses offered when editing an item (any other text up to 24 characters works too). */
export const STATUS_HINTS = ['In 0.5.0', 'In 0.5.1', 'In 0.5.2', 'In 0.5.3', 'In 0.5.4', 'In 0.5.5', 'In 0.5.6', 'In 0.5.7', 'In 0.5.8', 'In 0.5.9', 'In beta', 'Researching', 'Building', 'Mocked up', 'Planned', 'Later', 'On hold', 'When data says', 'Requested', 'Done'];
/** The lanes the project's roadmap fills; Requested is the players' and admins' own. */
export const PROJECT_LANES = ['shipping', 'next', 'later'];

/** Lane releases the project's roadmap sets. */
export const STARTING_RELEASES = { shipping: '0.5.9', next: '0.5.10' };

/** The project's roadmap as it stands for this release (STARTING_RELEASES.shipping): what an
 * empty roadmap starts from, and what "Update from the project's roadmap" brings one up to.
 * Requested items start hidden from players. */
export const STARTING_ITEMS = [
  ['shipping', 'Global matchmaking', 'One matchmaking server for everyone on the community network, so every search finds players from every region, and the game plays through the nearest relay: Falkenstein, Beauharnois, Santiago and Singapore (Silicon Valley and Sydney were retired in 0.5.7).', ['Server', 'Network'], 'In 0.5.0'],
  ['shipping', 'Fair play', 'Bans that hold across the network and for the PC, the game reporting a sped-up clock or changed code, other players\' games noticing impossible movement, Report a player from the overlay, and match recordings for the admins. Report only: people decide.', ['Overlay', 'Server'], 'In 0.5.0'],
  ['shipping', 'Crash and rubberbanding fixes', 'Six crashes in the game\'s own code patched, and the rubberbanding of long sessions in 0.4.6 and 0.4.7 found and fixed.', ['Overlay'], 'In 0.5.0'],
  ['shipping', 'A redesigned launcher', 'One native app for Windows, Linux and the Steam Deck, in a dark or a light look, with a Play button that says whether you\'re ready, and the overlay to match.', ['Launcher', 'Overlay'], 'In 0.5.0'],
  ['shipping', 'Matches, and lobbies that carry on', 'Every public match on a tab of its own, to join one, queue for a seat or start your own; the lobby carries on when its host leaves.', ['Launcher', 'Overlay'], 'In 0.5.0'],
  ['shipping', 'Fixes after the move to one network', 'The ping shown is your nearest relay\'s, in the launcher and the overlay; chat scrolls in the overlay; typing the community network\'s address works.', ['Launcher', 'Overlay'], 'In 0.5.1'],
  ['shipping', 'Joins that work', 'The server checks a forwarded port really lets others in before connecting them directly, and moves a player whose joins keep failing to the relay; two PCs behind one router both get through; the launcher learns which way works on each network you play on; the connection test names VPN adapters and lets the game through Windows Firewall.', ['Network', 'Launcher'], 'In 0.5.2'],
  ['shipping', 'Playing where UDP is blocked', 'The game goes through the server over HTTPS (port 443) on networks that block its own traffic, found by the launcher at each start.', ['Network', 'Launcher'], 'In 0.5.2'],
  ['shipping', 'Fair play, round two', 'The match\'s rules and every weapon\'s stats compared between the games in a match, so an edited one shows; cheat switches on a player\'s own character and live weapons; the checks report while a match runs. Report only.', ['Overlay', 'Server'], 'In 0.5.2'],
  ['shipping', 'Notices from the admins', 'A one-line notice above Play in every launcher within a minute (a known problem, a fix, news), and once in the overlay.', ['Launcher', 'Overlay'], 'In 0.5.2'],
  ['shipping', 'Start with Windows', 'The launcher can start when you sign in, minimised or in the tray, so friends and invitations reach you.', ['Launcher'], 'In 0.5.2'],
  ['shipping', 'Joins across relays, and crashes with Fusion Fix', 'Joining a host who plays directly on another relay works; a lobby nobody can get into on a quiet night goes through the relay after three players fail; the game no longer crashes at start with Fusion Fix installed; a co-op freeze after the weapons check is fixed.', ['Network', 'Overlay'], 'In 0.5.4'],
  ['shipping', 'Maintenance that says so', 'When the servers are closed for maintenance the launcher says until when, and the overlay warns before it starts.', ['Launcher', 'Server'], 'In 0.5.2'],
  ['shipping', 'Signing in through a nearby relay', 'For players whose connection to the matchmaking server in Canada loses its answers, or doesn\'t answer at all: the sign-in, the game\'s online services and the launcher\'s connection go through the relay near them instead.', ['Network', 'Launcher'], 'In 0.5.5'],
  ['shipping', 'Joining a match under way', 'Quick match, Join and the Matches tab take you into a match whose round has started; the queue is for full matches, and you join by yourself when a seat opens.', ['Launcher', 'Server'], 'In 0.5.5'],
  ['shipping', 'Joins that keep failing, round three', 'A player whose joins keep failing into a host others get into, or whose router forwards another port than the game uses, goes through the relay, for a week on that network; the game names the player it couldn\'t reach.', ['Network', 'Overlay'], 'In 0.5.5'],
  ['shipping', 'Join without an invitation', 'Join on a friend in a public match, or on a match in the Matches tab, takes you straight in, even when its round is under way; Quick match fills matches under way first.', ['Launcher', 'Overlay', 'Server'], 'In 0.5.6'],
  ['shipping', 'In-match chat: mute, and in reports', 'The overlay\'s Match tab mutes a player\'s in-match chat, players you\'ve blocked are never shown, and a report of a player carries their chat lines.', ['Overlay'], 'In 0.5.6'],
  ['shipping', 'Beta testing', 'Ask from the launcher to test what\'s coming: beta mode plays a beta\'s build on its own test server and puts your normal files back when you turn it off.', ['Launcher', 'Server'], 'In 0.5.7'],
  ['shipping', 'Fair play without the noise', 'Mods that load with the game aren\'t counted as cheating, sprinting isn\'t taken for speeding, and another player\'s nickname isn\'t taken for yours.', ['Overlay', 'Server'], 'In 0.5.7'],
  ['shipping', 'The game\'s lost content', 'The pre-order, DLC and Uplay-reward weapons, suits, skins and missions only Ubisoft\'s servers could hand out, for every player, and the 75-SP1 pistol the released game left out.', ['Overlay', 'Server'], 'In 0.5.8'],
  ['shipping', 'Fair play: known cheats and cheat tools', 'The public cheat tables and trainers recognised by what they change, known cheat tools running beside the game (only their names), and values a trainer holds: health, ammo, the execute meter, gadgets. Report only.', ['Overlay', 'Server'], 'In 0.5.8'],
  ['shipping', 'Sonar goggles on AMD graphics under Linux', 'The launcher gives the Steam launch option that fixes the spies\' sonar on DirectX 11 under Proton.', ['Launcher'], 'In 0.5.8'],
  ['shipping', 'A server that can\'t be reached says why', 'The launcher\'s sign-in message and log give the cause and where the server\'s name resolved.', ['Launcher'], 'In 0.5.8'],
  ['shipping', 'Fewer crashes', 'Three more crashes in the game\'s own code patched, no crash or hang on quitting, and FusionMod (Fusion Fix\'s older releases) waited for like Fusion Fix.', ['Overlay'], 'In 0.5.8'],
  ['shipping', 'Lobbies that add up', 'A player whose join never got in is no longer counted in the match (a lobby full with a seat empty), and a host migration leaves out the players the new host had dropped.', ['Server'], 'In 0.5.9'],
  ['shipping', 'Joins across relays, round two', 'A game reaches players at every relay even when the launcher picked no relay for it, and a direct player who still can\'t is moved to the relay at the first failure.', ['Overlay', 'Network'], 'In 0.5.9'],
  ['shipping', 'Fair play without 0.5.8\'s noise', 'The weapon check reads only the player\'s own weapons, held health counts only a hit undone, and 0.5.8\'s noisy reports aren\'t counted. Report only.', ['Overlay', 'Server'], 'In 0.5.9'],
  ['shipping', 'Holographic sight fix and quick-drop EMP', 'Two Spies vs Mercs game options, off until chosen: the holographic sight and the red dot swap sight models, and a Classic spy drops their EMP with one press of the whistle key. No game file changes.', ['Launcher', 'Overlay'], 'In 0.5.9'],
  ['next', 'Dedicated servers', 'Spies vs Mercs matches on servers instead of a player\'s PC: no host advantage, no host migration, and every hit refereed by the server. In beta; the other online modes come to it in turn.', ['Server', 'Network'], 'In beta'],
  ['next', 'Turning speed at high frame rates', 'The view turns slower with the mouse above 60 fps; a fix is in Settings › Beta features, now measuring the frame rate.', ['Launcher'], 'In beta'],
  ['next', 'Screen shake and field of view', 'Camera shake off and a wider field of view are in Settings › Beta features; they become normal game options once testers say they\'re right.', ['Launcher'], 'In beta'],
  ['next', 'Matchmaking failover', 'Another server takes over matchmaking if the matchmaking server goes down.', ['Network'], 'Planned'],
  ['later', 'More relays where players are', 'A relay comes, or comes back, where the Sessions page shows enough relayed players far from the four.', ['Network'], 'When data says'],
  ['later', 'Code signing for Windows', 'A signed launcher and DLL, so antivirus programs stop guessing.', ['Release'], 'Later'],
  // Requests quote players: admins only until someone chooses to show them. (0.4.2's two are
  // answered: disconnects by Sessions' endings, chat under Next.)
].map(([lane, title, body, tags, status, source = '']) => ({ lane, title, body, tags, status, public: lane !== 'requested', source }));

/** What "Update from the project's roadmap" sends: the project's items for Shipping, Next and
 * Later, in order, and the lanes' releases. */
export function projectRoadmap(starting = STARTING_ITEMS, releases = STARTING_RELEASES) {
  return { items: starting.filter(i => PROJECT_LANES.includes(i.lane)), releases };
}

const titleKey = t => (t || '').trim().toLowerCase();
const byOrder = (a, b) => ((a.position || 0) - (b.position || 0)) || (a.id - b.id);
/** An item's fields that differ from the project's, by the names the preview shows. */
function differing(old, item) {
  const fields = [];
  const tags = t => (t || []).map(s => s.trim()).join('\n');
  if ((old.title || '') !== item.title.trim()) fields.push('title');
  if ((old.body || '') !== (item.body || '').trim()) fields.push('text');
  if (tags(old.tags) !== tags(item.tags)) fields.push('tags');
  if ((old.status || '') !== (item.status || '').trim()) fields.push('status');
  if (Boolean(old.public) !== Boolean(item.public)) fields.push(item.public ? 'now public' : 'now hidden');
  if ((old.source || '') !== (item.source || '').trim()) fields.push('who asked');
  return fields;
}

/** What bringing the roadmap's items up to the project's would change, matched as the
 * coordinator matches them (roadmap.rs `update_from_project`): an item in Shipping, Next or Later
 * with the project item's title (whatever its case) becomes that item, the project's others are
 * added, and the rest go. Requested, and items made of players' suggestions, stay.
 * Answers { added, moved: [{item, from, fields}], changed: [{item, fields}], removed, kept, same }. */
export function projectChanges(current, starting = STARTING_ITEMS) {
  const ours = (current || []).filter(i => PROJECT_LANES.includes(i.lane));
  const open = ours.filter(i => !i.suggestion).sort(byOrder);
  const kept = ours.filter(i => i.suggestion);
  const out = { added: [], moved: [], changed: [], removed: [], kept, same: [] };
  for (const item of starting.filter(i => PROJECT_LANES.includes(i.lane))) {
    const at = open.findIndex(i => titleKey(i.title) === titleKey(item.title));
    if (at < 0) { out.added.push(item); continue; }
    const [old] = open.splice(at, 1);
    const fields = differing(old, item);
    if (old.lane !== item.lane) out.moved.push({ item, from: old.lane, fields });
    else if (fields.length) out.changed.push({ item, fields });
    else out.same.push(item);
  }
  out.removed = open;
  return out;
}

/** The pill class for an item's status. */
export function statusClass(status) {
  const s = (status || '').toLowerCase();
  if (/^in \d|^shipped|^done|^released/.test(s)) return 'ok';
  if (/build|mocked|progress|testing/.test(s)) return 'warn';
  if (/request/.test(s)) return 'info';
  return '';
}
