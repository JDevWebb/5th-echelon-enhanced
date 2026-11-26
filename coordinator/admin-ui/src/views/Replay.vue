<template>
  <div class="rp-head">
    <RouterLink class="btn" to="/replays">← Replays</RouterLink>
    <div class="rp-titles">
      <h1>{{ heading }}</h1>
      <p class="lead">{{ sub }}</p>
    </div>
    <div v-if="rec" class="row rp-actions">
      <button v-if="!local" type="button" class="btn" @click="copyLink">{{ copied ? 'Link copied' : `Copy link at ${clock(t)}` }}</button>
      <button v-if="files.length" type="button" class="btn" @click="download">{{ files.length > 1 ? `Download the ${files.length} recordings` : 'Download' }}</button>
    </div>
  </div>

  <div v-if="error" class="panel"><p class="err">{{ error }}</p></div>
  <section v-if="local && !rec" class="panel">
    <header><h2>Open recordings</h2></header>
    <p class="small">Match recordings (<span class="mono">.fer</span>) downloaded from this page, or from a player's
      <span class="mono">5th-echelon\recordings</span> folder. Pick one, or several of the same match to replay them together.
      They're read in this browser only: nothing is sent.</p>
    <label class="btn file">Choose recording files…
      <input type="file" accept=".fer" multiple @change="openFiles" />
    </label>
  </section>
  <div v-else-if="!rec && !error" class="panel"><div class="empty">{{ waiting }}</div></div>

  <template v-if="rec">
    <div class="rp-top">
      <section ref="stage" class="rp-stage" aria-label="The match">
        <div class="rp-view">
          <canvas v-show="view === 'top'" ref="canvas" class="rp-map" :width="size.w" :height="size.h" role="img" :aria-label="`Characters at ${clock(t)}`"></canvas>
          <Replay3D v-if="view === '3d'" :rec="rec" :map="map" :t="t" :cut="cutOn ? cut : Infinity" :follow="follow" />
          <div class="rp-over rp-tl">
            <div class="seg rp-seg" role="group" aria-label="View">
              <button type="button" :aria-pressed="String(view === 'top')" @click="view = 'top'">Top down</button>
              <button type="button" :aria-pressed="String(view === '3d')" @click="view = '3d'">3D</button>
            </div>
          </div>
          <div v-if="view === 'top' && floors.length > 1" class="rp-over rp-bl rp-floors" role="group" aria-label="Floor">
            <button v-for="fl in floorsShown" :key="fl.key" type="button" :aria-pressed="String(floor === fl.key)" @click="floor = fl.key">
              {{ fl.label }}<span class="muted"> · {{ fl.here }}</span>
            </button>
          </div>
          <div v-if="view === '3d'" class="rp-over rp-bl rp-cut">
            <label class="small nowrap"><input v-model="cutOn" type="checkbox" /> Cut away above</label>
            <input v-model.number="cut" :disabled="!cutOn" type="range" :min="cutRange[0]" :max="cutRange[1]" step="10" aria-label="Height cut away above" />
          </div>
          <div v-if="rounds.length" class="rp-over rp-tr">
            <span class="label">{{ roundNow ? `Round ${roundNow.n} of ${rounds.length}` : rounds.length ? `${rounds.length} rounds` : '' }}</span>
          </div>
          <div v-if="!map" class="rp-over rp-tr2">
            <label class="small file">Load the map file…<input type="file" accept=".femg" @change="loadMap" /></label>
          </div>
          <div v-if="follow != null" class="rp-over rp-br small">
            Following <b>{{ nameOf(follow) }}</b> · <button type="button" class="ghost small" @click="follow = null">stop <kbd>F</kbd></button>
          </div>
        </div>

        <div class="rp-transport">
          <svg
            class="rp-line" viewBox="0 0 1000 40" preserveAspectRatio="none" role="slider" tabindex="0"
            aria-label="Time in the recording" :aria-valuemin="0" :aria-valuemax="Math.round(rec.duration / 1000)"
            :aria-valuenow="Math.round(t / 1000)" :aria-valuetext="clock(t)"
            @pointerdown="scrubStart" @pointermove="scrubMove" @pointerup="scrubEnd" @pointercancel="scrubEnd"
          >
            <rect x="0" y="16" width="1000" height="10" rx="3" class="rp-track" />
            <rect v-for="r in rounds" :key="r.from" :x="pos(r.from)" y="16" :width="Math.max(2, pos(r.to) - pos(r.from))" height="10" rx="3" class="rp-round" />
            <rect x="0" y="16" :width="pos(t)" height="10" rx="3" class="rp-done" />
            <rect v-for="(k, i) in ticks" :key="i" :x="pos(k.t) - 1.5" :y="k.kind === 'round' ? 10 : 28" width="3" :height="k.kind === 'round' ? 22 : 10" rx="1" :class="`rp-tick ${k.kind}`" />
            <rect :x="pos(t) - 2" y="8" width="4" height="26" rx="2" class="rp-head-mark" />
          </svg>
          <div class="rp-controls">
            <button type="button" class="primary rp-play" :aria-label="playing ? 'Pause' : 'Play'" @click="toggle">{{ playing ? '❚❚' : '▶' }}</button>
            <button type="button" aria-label="Back 5 seconds" @click="step(-5000)">−5 s</button>
            <button type="button" aria-label="Forward 5 seconds" @click="step(5000)">+5 s</button>
            <span class="mono rp-clock">{{ clock(t) }} <span class="muted">/ {{ clock(rec.duration) }}</span></span>
            <div class="seg" role="group" aria-label="Speed">
              <button v-for="s in [0.25, 0.5, 1, 2, 4, 8]" :key="s" type="button" :aria-pressed="String(speed === s)" @click="speed = s">{{ s === 0.25 ? '¼' : s === 0.5 ? '½' : s }}×</button>
            </div>
            <span class="grow"></span>
            <span class="rp-legend small muted">
              <span><i class="kill"></i> kill</span><span><i class="flag"></i> look closer</span><span><i class="round"></i> round</span>
              <span><kbd>Space</kbd> play · <kbd>←</kbd><kbd>→</kbd> 5 s · <kbd>N</kbd> next</span>
            </span>
          </div>
        </div>
      </section>

      <aside class="rp-players panel" aria-label="Players">
        <div v-for="g in teams" :key="g.team" class="rp-team">
          <div class="rp-team-head" :style="{ color: g.colour }"><span class="label" :style="{ color: g.colour }">{{ g.label }}</span><span class="label">K / D</span></div>
          <button
            v-for="p in g.players" :key="p.id" type="button" class="rp-player" :aria-pressed="String(follow === p.id)"
            @click="follow = follow === p.id ? null : p.id"
          >
            <span class="rp-dot" :style="{ borderColor: g.colour, background: alive.get(p.id) ? g.colour : 'transparent' }" aria-hidden="true"></span>
            <span class="grow rp-player-text"><b>{{ p.name || `#${p.id}` }}</b><span class="small muted">{{ p.class }}{{ rec.sources ? ` · ${sourceText(rec.sources.get(p.id))}` : '' }}{{ alive.has(p.id) && !alive.get(p.id) ? ' · down' : '' }}</span></span>
            <span class="mono small">{{ p.kills }} / {{ p.deaths }}</span>
          </button>
        </div>
        <p class="small muted">Click a player to follow them (the 3D view's camera goes with them).</p>
      </aside>
    </div>

    <section class="panel">
      <div class="tabs rp-tabs" role="tablist" aria-label="About this match">
        <button v-for="[id, label] in TABS" :key="id" type="button" role="tab" :aria-selected="String(tab === id)" @click="tab = id">{{ label }}</button>
      </div>

      <template v-if="tab === 'events'">
        <div class="rp-filters" role="group" aria-label="Show">
          <button v-for="[id, label] in FILTERS" :key="id" type="button" :aria-pressed="String(only === id)" :disabled="id === 'mine' && follow == null" @click="only = id">{{ id === 'mine' && follow != null ? `Only ${nameOf(follow)}` : label }}</button>
        </div>
        <div v-if="!feedShown.length" class="empty">Nothing of that kind.</div>
        <ol v-else class="rp-feed">
          <li v-for="(e, i) in feedShown" :key="i">
            <button type="button" class="ghost" :class="{ now: Math.abs(e.t - t) < 1500 }" @click="seek(e.t)">
              <span class="mono small muted">{{ clock(e.t) }}</span>
              <i :class="`rp-mark ${e.kind}`" aria-hidden="true"></i>
              <span class="grow">{{ e.text }}</span>
              <span v-if="e.kind === 'flag'" class="chip warn">look closer</span>
            </button>
          </li>
        </ol>
      </template>

      <template v-else-if="tab === 'players'">
        <p v-if="missing.length" class="small warn-text">Not here: {{ missing.join('; ') }}</p>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Who</th><th>Character</th><th>Team</th><th v-if="rec.sources">From</th><th class="r">Shots</th><th class="r">Deaths</th><th class="r">Kills</th><th class="r">Fastest (units/s)</th></tr></thead>
            <tbody>
              <tr v-for="p in table" :key="p.id">
                <td><span class="swatch" :style="{ background: colour(p) }"></span> <b>{{ p.name || `#${p.id}` }}</b></td>
                <td class="small">{{ p.class }}</td>
                <td class="small">{{ teamLabel(p.team) }}</td>
                <td v-if="rec.sources" class="small">{{ sourceText(rec.sources.get(p.id)) }}</td>
                <td class="r">{{ p.shots }}</td>
                <td class="r">{{ p.deaths }}</td>
                <td class="r">{{ p.kills }}</td>
                <td class="r">{{ Math.round(p.fastest) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </template>

      <template v-else-if="tab === 'closer'">
        <p class="small muted">Each character's most, largest first: numbers to check, not verdicts. Click one to go there.</p>
        <div class="closer">
          <div v-for="[label, unit, list] in closer" :key="label">
            <h3 class="small">{{ label }}</h3>
            <div v-if="!list.length" class="small muted">none recorded</div>
            <ul v-else class="rp-list">
              <li v-for="x in list" :key="x.id"><button type="button" class="ghost small" @click="seek(x.t)"><span class="mono">{{ clock(x.t) }}</span> {{ nameOf(x.id) }}: {{ Math.round(x.value) }} {{ unit }}</button></li>
            </ul>
          </div>
        </div>
      </template>

      <template v-else-if="tab === 'files'">
        <div class="rp-files">
          <p class="small">{{ rec.merged ? `${rec.merged} players' recordings together: each player from their own where there is one.` : `As ${rec.header.recorder || 'the recording player'}'s game saw it.` }}</p>
          <p v-if="missing.length" class="small warn-text">Not here: {{ missing.join('; ') }}</p>
          <p class="small muted">Map: {{ mapNote }}</p>
          <div class="row">
            <label class="btn file">{{ map ? 'Another map file…' : 'Load the map file…' }}<input type="file" accept=".femg" @change="loadMap" /></label>
            <button v-if="files.length" type="button" class="btn" @click="download">{{ files.length > 1 ? `Download the ${files.length} recordings` : 'Download the recording' }}</button>
            <RouterLink class="btn" to="/replay/files">Open recording files</RouterLink>
          </div>
          <div v-if="!local" class="rp-delete">
            <h3 class="small">Delete this recording</h3>
            <p class="small muted">When it's no longer needed for fair-play reviews: here and in R2.</p>
            <div class="row">
              <button v-if="!confirmDelete" class="small danger" type="button" :disabled="deletingRec" @click="confirmDelete = true">Delete this recording…</button>
              <template v-else>
                <button class="small danger" type="button" :disabled="deletingRec" @click="deleteRecording">Yes, delete it</button>
                <button class="small" type="button" :disabled="deletingRec" @click="confirmDelete = false">Keep it</button>
              </template>
              <span class="small muted">{{ deletedRec }}</span>
            </div>
          </div>
        </div>
      </template>
    </section>
  </template>
</template>

<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRoute } from 'vue-router';
import Replay3D from '../components/Replay3D.vue';
import { api, ApiError } from '../lib/api.js';
import { fmt } from '../lib/fmt.js';
import { keepMap, keptMap, mapFile, readMap, sameMap } from '../lib/mapgeo.js';
import { findings, floorsOf, frameAt, index, merge, readRecording, roundsOf } from '../lib/replay.js';
import { session } from '../lib/session.js';

const props = defineProps({ server: { type: String, default: '' }, player: { type: String, default: '' }, id: { type: String, default: '' } });
// /replay/files: recordings opened from this computer, none fetched.
const local = computed(() => !props.id);
// Retention (0.5.7): an admin deletes a recording that's no longer needed (here and in R2).
const confirmDelete = ref(false);
const deletingRec = ref(false);
const deletedRec = ref('');
async function deleteRecording() {
  deletingRec.value = true;
  try {
    const d = await api('DELETE', `/recordings/${encodeURIComponent(props.server)}/${encodeURIComponent(props.id)}`);
    deletedRec.value = d.left_in_r2?.length ? 'Deleted here; still in R2: the coordinator\'s R2 key can\'t delete (delete it in the dashboard).' : 'Deleted.';
    confirmDelete.value = false;
  } catch (e) {
    deletedRec.value = e.message;
  } finally {
    deletingRec.value = false;
  }
}
// The recordings' own bytes, to download: [{ name, bytes }].
const files = ref([]);

const rec = ref(null);
const error = ref('');
const waiting = ref('Asking the player\'s server for the recording…');
const canvas = ref(null);
const t = ref(0);
const playing = ref(false);
const speed = ref(1);
const zFrom = ref(0);
const zTo = ref(0);
const size = ref({ w: 900, h: 600 });

// The 3D view, and the map's geometry (map-geometry's file, from the admin's own game).
const view = ref('top');
const map = ref(null);
const cutOn = ref(true);
const cut = ref(0);
const follow = ref(null);
const cutRange = computed(() => (rec.value?.box ? [rec.value.box.z0 - 200, rec.value.box.z1 + 800] : [0, 1000]));
const mapNote = computed(() => {
  if (view.value === 'top' && map.value) return `the map from your game (${map.value.name}), a floor plan of the heights shown`;
  if (map.value) return `the map from your game (${map.value.name}): drag to turn, scroll to zoom, right-drag to move`;
  const want = mapFile(rec.value?.header.map);
  return `no map yet: make it with map-geometry from your game and load ${want ? `${want}.femg (${rec.value.header.map})` : `the file for ${rec.value?.header.map || 'this map'}`}`;
});
async function useMap(bytes, keep) {
  try {
    const m = await readMap(bytes);
    if (sameMap(rec.value?.header.map, m.name) === false) {
      const want = mapFile(rec.value.header.map);
      error.value = `That's ${m.name}; this recording is on ${rec.value.header.map}${want ? ` (${want})` : ''}.`;
      setTimeout(() => { error.value = ''; }, 4000);
      return;
    }
    map.value = Object.freeze(m);
    if (keep) await keepMap(m.name, bytes);
  } catch (e) {
    error.value = `Couldn't read the map file: ${e.message}`;
  }
}
async function loadMap(e) {
  const file = e.target.files?.[0];
  if (file) await useMap(new Uint8Array(await file.arrayBuffer()), true);
  e.target.value = '';
}
// The map this browser kept for the recording's, in either view.
watch(rec, async r => {
  if (!map.value && r?.header.map) {
    const kept = (await keptMap(mapFile(r.header.map))) || (await keptMap(r.header.map));
    if (kept) await useMap(kept, false);
  }
});

const title = computed(() => `${wanted.value.length > 1 ? 'Match replay' : 'Replay'}${rec.value?.header.map ? `: ${rec.value.header.map}` : ''}`);
const sub = computed(() => {
  const h = rec.value?.header;
  if (!h) return local.value ? 'Recordings from this computer' : `Recording ${props.id} on ${props.server}`;
  const when = h.started ? new Date(h.started * 1000).toLocaleString() : 'an unknown time';
  return `${(h.mode || 'unknown mode').replace(/^E|MatchManager$/g, '')} · recorded by ${h.recorder || '?'} at ${when} (their clock) · add-on ${h.build || '?'}`;
});
const named = computed(() => [...(rec.value?.pawns.values() || [])].filter(p => p.name).length);
const kills = computed(() => (rec.value?.events || []).filter(e => e.kind === 'kill'));
const nameOf = id => rec.value?.pawns.get(id)?.name || `#${id}`;
const table = computed(() => [...(rec.value?.pawns.values() || [])].map(p => ({ ...p, ...rec.value.tally.get(p.id) })).sort((a, b) => a.team - b.team || a.name.localeCompare(b.name)));
// Whose recording a character came from; for a player's own, how far the others saw them
// from it (their own track is their own word: a doctored one, or rubberbanding, shows here).
const sourceText = s => {
  if (!s) return '?';
  if (s.conflict) return `claimed by two recordings: shown as ${s.recorder}'s game saw them`;
  if (!s.own) return `seen by ${s.recorder || '?'}`;
  return s.apart == null ? 'their own recording' : `their own recording; others saw them ${(s.apart / 100).toFixed(1)} m from it (median)`;
};

const closer = computed(() => {
  if (!rec.value) return [];
  const f = findings(rec.value);
  return [
    ['Sharpest turn just before a shot', '° in 100 ms', f.turns],
    ['Longest shot', 'm', f.shots],
    ['Fastest over a second', 'units/s', f.speeds],
  ];
});

// The viewer (the admin redesign, 0.5.7): tabs under the map, teams beside it, floors, rounds
// and what's worth a look on the timeline.
const TABS = computed(() => [['events', 'What happened'], ['players', 'Players and numbers'], ['closer', 'Look closer'], ['files', `Recordings (${Math.max(1, files.value.length)})`]]);
const FILTERS = [['all', 'Everything'], ['kills', 'Kills and deaths'], ['rounds', 'Rounds'], ['flag', 'Look closer'], ['mine', 'Only who you follow']];
const tab = ref('events');
const only = ref('all');
const stage = ref(null);
const copied = ref(false);
const modeName = computed(() => {
  const m = rec.value?.header.mode || '';
  if (/SpyVSMerc/i.test(m)) return 'Spies vs Mercs';
  if (/coop/i.test(m)) return 'Co-op';
  return m.replace(/^E|MatchManager$/g, '').replace(/([a-z])([A-Z])/g, '$1 $2');
});
const heading = computed(() => (rec.value ? `${rec.value.header.map || 'A match'}${modeName.value ? ` · ${modeName.value}` : ''}` : local.value ? 'Open recordings' : 'Replay'));

/** A team's name, by its characters' classes (Spies, Mercs), else its number. */
function teamLabel(team) {
  if (team < 0) return 'Others';
  const classes = [...(rec.value?.pawns.values() || [])].filter(p => p.team === team).map(p => p.class || '').join(' ');
  if (/spy/i.test(classes)) return 'Spies';
  if (/merc/i.test(classes)) return 'Mercs';
  return `Team ${team + 1}`;
}
const teams = computed(() => {
  const by = new Map();
  for (const p of table.value) {
    if (!by.has(p.team)) by.set(p.team, []);
    by.get(p.team).push(p);
  }
  return [...by.entries()].sort((a, b) => (a[0] < 0) - (b[0] < 0) || a[0] - b[0]).map(([team, players]) => ({ team, label: teamLabel(team), colour: colour({ team }), players }));
});
const frameNow = computed(() => {
  const i = rec.value ? frameAt(rec.value.frames, t.value) : null;
  return i == null ? null : rec.value.frames[i];
});
const alive = computed(() => new Map((frameNow.value?.pawns || []).map(c => [c.id, c.health > 0])));

// Floors: the heights characters were at, in clusters more than 200 units apart (one with under
// 3% of the samples left out); upper first. One floor: none to pick.
const floor = ref('all');
const floors = computed(() => floorsOf(rec.value?.frames || []));
const floorsShown = computed(() => {
  const here = (z0, z1) => (frameNow.value?.pawns || []).filter(c => c.at[2] >= z0 && c.at[2] <= z1).length;
  return [{ key: 'all', label: 'All', here: (frameNow.value?.pawns || []).length }, ...floors.value.map(f => ({ ...f, here: here(f.z0, f.z1) }))];
});
watch([floor, floors], () => {
  const b = rec.value?.box;
  if (!b) return;
  const f = floors.value.find(x => x.key === floor.value);
  zFrom.value = f ? f.z0 : b.z0;
  zTo.value = f ? f.z1 : b.z1;
});

// Rounds: from each "started" state to the state after it.
const rounds = computed(() => (rec.value ? roundsOf(rec.value.events, rec.value.duration) : []));
const roundNow = computed(() => rounds.value.find(r => t.value >= r.from && t.value <= r.to) || null);

// What's worth a look: the sharpest turns just before a shot (60° or more in 100 ms) and the
// fastest anyone moved (past 1,200 units a second).
const flagged = computed(() => {
  if (!rec.value) return [];
  const f = findings(rec.value, 3);
  return [
    ...f.turns.filter(x => x.value >= 60).map(x => ({ t: x.t, who: [x.id], text: `${nameOf(x.id)} turned ${Math.round(x.value)}° in 100 ms just before a shot` })),
    ...f.speeds.filter(x => x.value > 1200).map(x => ({ t: x.t, who: [x.id], text: `${nameOf(x.id)} moved ${fmt.n(Math.round(x.value))} units a second` })),
  ];
});
const feed = computed(() => {
  const out = [];
  for (const r of rounds.value) {
    out.push({ t: r.from, kind: 'round', who: [], text: `Round ${r.n} started` });
    if (r.to < rec.value.duration) out.push({ t: r.to, kind: 'round', who: [], text: `Round ${r.n} over` });
  }
  for (const e of rec.value?.events || []) {
    if (e.kind === 'kill') out.push({ t: e.t, kind: 'kill', who: [e.killer, e.victim], text: `${nameOf(e.killer)} killed ${nameOf(e.victim)}` });
    else if (e.kind === 'death') out.push({ t: e.t, kind: 'death', who: [e.id], text: `${nameOf(e.id)} died` });
  }
  for (const f of flagged.value) out.push({ ...f, kind: 'flag' });
  return out.sort((a, b) => a.t - b.t);
});
const feedShown = computed(() => feed.value.filter(e => only.value === 'all'
  || (only.value === 'kills' && (e.kind === 'kill' || e.kind === 'death'))
  || (only.value === 'rounds' && e.kind === 'round')
  || (only.value === 'flag' && e.kind === 'flag')
  || (only.value === 'mine' && e.who.includes(follow.value))));
const ticks = computed(() => feed.value.filter(e => e.kind !== 'death').map(e => ({ t: e.t, kind: e.kind })));
const pos = ms => (rec.value?.duration ? (1000 * Math.max(0, Math.min(ms, rec.value.duration))) / rec.value.duration : 0);

// The timeline: click or drag to go there.
let scrubbing = false;
const timeAt = e => {
  const r = e.currentTarget.getBoundingClientRect();
  return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width)) * rec.value.duration;
};
function scrubStart(e) {
  scrubbing = true;
  e.currentTarget.setPointerCapture?.(e.pointerId);
  t.value = timeAt(e);
}
function scrubMove(e) { if (scrubbing) t.value = timeAt(e); }
function scrubEnd() { scrubbing = false; }
const step = ms => { if (rec.value) t.value = Math.max(0, Math.min(rec.value.duration, t.value + ms)); };

/** This replay's address at this moment (`?t=` seconds), to send another admin. */
async function copyLink() {
  const q = new URLSearchParams({ ...route.query, t: String(Math.round(t.value / 1000)) });
  const link = `${location.origin}${location.pathname}#${route.path}?${q}`;
  try {
    await navigator.clipboard.writeText(link);
    copied.value = true;
    setTimeout(() => { copied.value = false; }, 2000);
  } catch {
    window.prompt('The link:', link);
  }
}

const clock = ms => {
  const s = Math.floor(ms / 1000);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
};

// Spies and mercs by team, others grey; the colours come from the page's own theme.
const css = name => getComputedStyle(document.documentElement).getPropertyValue(name).trim() || '#888';
const colour = p => (p.team === 0 ? css('--info') : p.team === 1 ? css('--warn') : css('--muted'));

// The recordings to play: this one, and with `?with=server~player~id,...` the others of
// the same match (the Match page's "Replay the whole match"), merged into one.
const route = useRoute();
const wanted = computed(() => [
  { server: props.server, player: props.player, id: props.id },
  ...String(route.query.with || '')
    .split(',')
    .filter(Boolean)
    .map(w => {
      const [server, player, id] = w.split('~');
      return { server, player, id };
    })
    .filter(w => w.server && w.player && /^[0-9a-f]{16}$/.test(w.id || '')),
]);
const missing = ref([]);

/** One recording, with the name of the account that sent it (the coordinator's, never the
 * recording's or the address's): asked for once (it says when it's here already), then
 * fetched until the server sent it, about three minutes at most. */
async function fetchOne(w) {
  const asked = await api('POST', `/recordings/${encodeURIComponent(w.server)}/${encodeURIComponent(w.player)}/${encodeURIComponent(w.id)}`);
  if (asked.status === 'pending') waiting.value = 'Asked the players\' servers for the recordings: they come with each server\'s next pulse or two…';
  for (let tries = 0; tries < 60 && !stopped; tries++) {
    const resp = await fetch(`/api/recordings/${encodeURIComponent(w.server)}/${encodeURIComponent(w.id)}`, { credentials: 'same-origin' });
    if (resp.status === 401) { session.signedOut(); throw new Error('signed out'); }
    if (resp.ok && resp.status === 200) {
      const bytes = new Uint8Array(await resp.arrayBuffer());
      return { ...(await readRecording(bytes)), owner: asked.name || '', bytes, id: w.id };
    }
    const body = await resp.json().catch(() => ({}));
    if (resp.status === 202 && (body.status === 'failed' || body.status === 'expired')) throw new Error(body.message || 'The server couldn\'t send it.');
    if (resp.status !== 202) throw new ApiError(resp.status, body);
    await new Promise(r => setTimeout(r, 3000));
  }
  throw new Error('The server hasn\'t sent it in three minutes: it may be offline.');
}

async function load() {
  if (local.value) return;
  const results = await Promise.allSettled(wanted.value.map(fetchOne));
  if (stopped) return;
  const got = results.filter(r => r.status === 'fulfilled').map(r => r.value);
  missing.value = results.map((r, i) => (r.status === 'rejected' ? `${wanted.value[i].id}: ${r.reason?.message || r.reason}` : null)).filter(Boolean);
  await show(got);
}
/** Recordings picked on this computer: whose they are is the files' own word (their
 * recorder), not the coordinator's. */
async function openFiles(e) {
  const picked = [...(e.target.files || [])];
  e.target.value = '';
  if (!picked.length) return;
  error.value = '';
  const results = await Promise.allSettled(picked.map(async f => {
    const bytes = new Uint8Array(await f.arrayBuffer());
    const r = await readRecording(bytes);
    return { ...r, owner: r.header.recorder || '', bytes, id: f.name.replace(/\.fer$/i, '') };
  }));
  missing.value = results.map((r, i) => (r.status === 'rejected' ? `${picked[i].name}: ${r.reason?.message || r.reason}` : null)).filter(Boolean);
  await show(results.filter(r => r.status === 'fulfilled').map(r => r.value));
}
/** Saves the recordings this page has (each as the server kept it), to open later with
 * "Open recording files". */
function download() {
  files.value.forEach((f, i) => setTimeout(() => {
    const a = document.createElement('a');
    a.href = URL.createObjectURL(new Blob([f.bytes], { type: 'application/octet-stream' }));
    a.download = f.name;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  }, i * 300));
}
const fileName = g => `${[g.header.map, g.header.recorder, g.id].filter(Boolean).join(' - ').replace(/[^\w .()-]+/g, '_')}.fer`;
async function show(got) {
  const owners = got.map(g => g.owner);
  files.value = got.map(g => ({ name: fileName(g), bytes: g.bytes }));
  if (!got.length) {
    error.value = missing.value.join('; ') || 'No recording came.';
    return;
  }
  try {
    if (got.length === 1) {
      rec.value = { header: got[0].header, ...index(got[0].records), sources: null };
    } else {
      const m = merge(got, owners);
      rec.value = { header: m.header, ...index(m.records), sources: m.sources, merged: got.length - m.left.length };
      missing.value = [...missing.value, ...m.left.map(w => `${w}'s: too far in time from the others to be the same match`)];
    }
    if (rec.value.box) { zFrom.value = rec.value.box.z0; zTo.value = rec.value.box.z1; cut.value = rec.value.box.z1 + 150; }
    // Opened at a moment (`?t=` seconds: a beta bug report's, BP13): a little before it.
    const at = Number(route.query.t);
    if (at > 0) t.value = Math.max(0, Math.min(at * 1000 - 2000, rec.value.duration || at * 1000));
    await nextTick();
    fit();
    draw();
  } catch (e) {
    error.value = `Couldn't read the recordings: ${e.message}`;
  }
}

// Playback: the clock moves with the frames the browser draws.
let raf = 0;
let last = 0;
let stopped = false;
function frame(now) {
  if (!playing.value) return;
  if (last) t.value = Math.min(rec.value.duration, t.value + (now - last) * speed.value);
  last = now;
  if (t.value >= rec.value.duration) playing.value = false;
  else raf = requestAnimationFrame(frame);
}
function toggle() {
  if (!rec.value) return;
  if (!playing.value && t.value >= rec.value.duration) t.value = 0;
  playing.value = !playing.value;
  last = 0;
  if (playing.value) raf = requestAnimationFrame(frame);
}
function seek(at) {
  t.value = Math.max(0, at - 2000);
  stage.value?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
}
// Space plays and pauses, the arrows go 5 s, N to the next event, F stops following.
const keys = e => {
  const tag = document.activeElement?.tagName;
  if (['INPUT', 'SELECT', 'TEXTAREA'].includes(tag) || e.ctrlKey || e.metaKey || e.altKey || !rec.value) return;
  if (e.code === 'Space' && tag !== 'BUTTON') {
    e.preventDefault();
    toggle();
  } else if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
    e.preventDefault();
    step(e.key === 'ArrowLeft' ? -5000 : 5000);
  } else if (e.key === 'n' || e.key === 'N') {
    const next = feed.value.find(x => x.t > t.value + 2500);
    if (next) t.value = Math.max(0, next.t - 2000);
  } else if (e.key === 'f' || e.key === 'F') {
    follow.value = null;
  }
};

function fit() {
  const el = canvas.value;
  if (!el) return;
  const w = Math.max(320, Math.min(el.parentElement.clientWidth, 1400));
  size.value = { w, h: Math.round(w * 0.62) };
}

// World (x, y; z up) to canvas, keeping its shape, with a margin.
function projector() {
  const b = rec.value.box;
  const { w, h } = size.value;
  const pad = 30;
  const sx = (w - pad * 2) / Math.max(1, b.x1 - b.x0);
  const sy = (h - pad * 2) / Math.max(1, b.y1 - b.y0);
  const s = Math.min(sx, sy);
  const ox = (w - (b.x1 - b.x0) * s) / 2;
  const oy = (h - (b.y1 - b.y0) * s) / 2;
  return { s, at: ([x, y]) => [ox + (x - b.x0) * s, oy + (y - b.y0) * s] };
}

// The top-down view's floor plan from the map file: each placed mesh's triangles within the
// heights shown (the floor under the lowest, a storey above the highest: no roofs), floors
// filled and walls drawn as lines, in world units; drawn once per map, size and heights.
// Lights and vegetation (map_geometry's kinds 2 and 4) left out.
const FLOOR_BELOW = 150;
const WALLS_ABOVE = 250;
let plan = null;
let world = null;
// The map's triangles in world units, once per map: 9 floats each (three corners), and per
// triangle its lowest and highest point and whether it's flat (a floor or a step).
function worldTriangles(m) {
  if (world?.map === m) return world;
  let n = 0;
  for (const inst of m.instances) if (inst.kind !== 2 && inst.kind !== 4) n += m.meshes[inst.mesh].indices.length / 3;
  const pts = new Float32Array(n * 9);
  const zMin = new Float32Array(n);
  const zMax = new Float32Array(n);
  const flat = new Uint8Array(n);
  let k = 0;
  for (const inst of m.instances) {
    if (inst.kind === 2 || inst.kind === 4) continue;
    const q = inst.placement;
    const pos = m.meshes[inst.mesh].positions;
    const idx = m.meshes[inst.mesh].indices;
    for (let i = 0; i + 2 < idx.length; i += 3, k++) {
      let lo = Infinity, hi = -Infinity;
      for (let j = 0; j < 3; j++) {
        const a = idx[i + j] * 3;
        const x = pos[a], y = pos[a + 1], z = pos[a + 2];
        const o = k * 9 + j * 3;
        pts[o] = q[0] * x + q[3] * y + q[6] * z + q[9];
        pts[o + 1] = q[1] * x + q[4] * y + q[7] * z + q[10];
        pts[o + 2] = q[2] * x + q[5] * y + q[8] * z + q[11];
        lo = Math.min(lo, pts[o + 2]);
        hi = Math.max(hi, pts[o + 2]);
      }
      zMin[k] = lo;
      zMax[k] = hi;
      // Flat or steep (a wall), by its normal's height.
      const o = k * 9;
      const ux = pts[o + 3] - pts[o], uy = pts[o + 4] - pts[o + 1], uz = pts[o + 5] - pts[o + 2];
      const tx = pts[o + 6] - pts[o], ty = pts[o + 7] - pts[o + 1], tz = pts[o + 8] - pts[o + 2];
      const nx = uy * tz - uz * ty, ny = uz * tx - ux * tz, nz = ux * ty - uy * tx;
      flat[k] = Math.abs(nz) > 0.7 * Math.hypot(nx, ny, nz) ? 1 : 0;
    }
  }
  world = { map: m, n: k, pts, zMin, zMax, flat };
  return world;
}
function floorPlan(p, w, h) {
  const m = map.value;
  if (!m) return null;
  const key = `${m.name}|${w}|${h}|${zFrom.value}|${zTo.value}|${css('--muted')}`;
  if (plan?.key === key) return plan.canvas;
  // A height slider being dragged: the last plan until it settles.
  if (plan && performance.now() - plan.at < 400) {
    clearTimeout(plan.again);
    plan.again = setTimeout(draw, 400);
    return plan.canvas;
  }
  const tri = worldTriangles(m);
  const c = plan?.canvas || document.createElement('canvas');
  c.width = w;
  c.height = h;
  const g = c.getContext('2d');
  g.clearRect(0, 0, w, h);
  const lo = zFrom.value - FLOOR_BELOW;
  const hi = zTo.value + WALLS_ABOVE;
  const floors = new Path2D();
  const walls = new Path2D();
  const { pts } = tri;
  for (let k = 0; k < tri.n; k++) {
    if (tri.zMax[k] < lo || tri.zMin[k] > hi) continue;
    if (tri.flat[k] && tri.zMax[k] > zTo.value + 40) continue;
    const o = k * 9;
    const [ax, ay] = p.at([pts[o], pts[o + 1]]);
    const [bx, by] = p.at([pts[o + 3], pts[o + 4]]);
    const [cx, cy] = p.at([pts[o + 6], pts[o + 7]]);
    const path = tri.flat[k] ? floors : walls;
    path.moveTo(ax, ay); path.lineTo(bx, by); path.lineTo(cx, cy); path.closePath();
  }
  g.fillStyle = css('--muted');
  g.globalAlpha = 0.16;
  g.fill(floors);
  g.globalAlpha = 0.55;
  g.strokeStyle = css('--muted');
  g.lineWidth = 1;
  g.stroke(walls);
  g.globalAlpha = 1;
  plan = { key, canvas: c, at: performance.now(), again: 0 };
  return c;
}

function draw() {
  const el = canvas.value;
  const r = rec.value;
  if (!el || !r || !r.box) return;
  const g = el.getContext('2d');
  const { w, h } = size.value;
  g.clearRect(0, 0, w, h);
  g.fillStyle = css('--panel-2');
  g.fillRect(0, 0, w, h);
  const p = projector();
  const fp = floorPlan(p, w, h);
  if (fp) g.drawImage(fp, 0, 0);
  const inFloor = z => z >= zFrom.value - 1 && z <= zTo.value + 1;
  const i = frameAt(r.frames, t.value);
  // Scale: a 10 m bar (1000 units).
  g.strokeStyle = css('--muted');
  g.fillStyle = css('--muted');
  g.lineWidth = 2;
  g.beginPath(); g.moveTo(16, h - 16); g.lineTo(16 + 1000 * p.s, h - 16); g.stroke();
  g.font = `12px ${css('--sans') || 'sans-serif'}`;
  g.fillText('10 m', 16, h - 22);
  if (i == null) return;
  // Trails: the last 3 seconds.
  const from = frameAt(r.frames, t.value - 3000) ?? 0;
  const trails = new Map();
  for (let k = from; k <= i; k++) for (const c of r.frames[k].pawns) {
    if (!trails.has(c.id)) trails.set(c.id, []);
    trails.get(c.id).push(c.at);
  }
  for (const [id, pts] of trails) {
    const who = r.pawns.get(id) || { team: -1 };
    g.strokeStyle = colour(who);
    g.globalAlpha = 0.35;
    g.lineWidth = 2;
    g.beginPath();
    pts.forEach((pt, k) => {
      const [x, y] = p.at(pt);
      // A jump (a respawn) breaks the line.
      if (k && Math.hypot(pt[0] - pts[k - 1][0], pt[1] - pts[k - 1][1]) > 1500) g.moveTo(x, y);
      else if (k) g.lineTo(x, y);
      else g.moveTo(x, y);
    });
    g.stroke();
  }
  g.globalAlpha = 1;
  // Shots in the last second, fading.
  for (const s of r.shots) {
    if (s.t > t.value || s.t < t.value - 1000) continue;
    const who = r.pawns.get(s.id) || { team: -1 };
    g.globalAlpha = (inFloor(s.from[2]) ? 0.9 : 0.25) * (1 - (t.value - s.t) / 1000);
    g.strokeStyle = colour(who);
    g.lineWidth = 1.5;
    const [ax, ay] = p.at(s.from);
    const [bx, by] = p.at(s.to);
    g.beginPath(); g.moveTo(ax, ay); g.lineTo(bx, by); g.stroke();
    g.beginPath(); g.arc(bx, by, 3, 0, Math.PI * 2); g.stroke();
  }
  g.globalAlpha = 1;
  // The characters: where, facing, alive or not, firing.
  for (const c of r.frames[i].pawns) {
    const who = r.pawns.get(c.id) || { team: -1, name: '' };
    const [x, y] = p.at(c.at);
    const yaw = (c.yaw / 65536) * Math.PI * 2;
    g.globalAlpha = inFloor(c.at[2]) ? 1 : 0.2;
    g.strokeStyle = colour(who);
    g.fillStyle = colour(who);
    g.lineWidth = 2;
    g.beginPath(); g.moveTo(x, y); g.lineTo(x + Math.cos(yaw) * 16, y + Math.sin(yaw) * 16); g.stroke();
    g.beginPath(); g.arc(x, y, 6, 0, Math.PI * 2);
    if (c.health > 0) g.fill(); else g.stroke();
    if (c.firing) { g.beginPath(); g.arc(x, y, 10, 0, Math.PI * 2); g.stroke(); }
    if (c.id === follow.value) { g.globalAlpha = 1; g.lineWidth = 2; g.beginPath(); g.arc(x, y, 15, 0, Math.PI * 2); g.stroke(); }
    g.fillStyle = css('--text');
    g.fillText(who.name || `#${c.id}`, x + 9, y - 8);
  }
  g.globalAlpha = 1;
}

watch([t, zFrom, zTo, size, map, follow, view], () => nextTick(draw));
const onResize = () => { fit(); draw(); };
onMounted(() => {
  load();
  window.addEventListener('keydown', keys);
  window.addEventListener('resize', onResize);
});
onBeforeUnmount(() => {
  stopped = true;
  cancelAnimationFrame(raf);
  window.removeEventListener('keydown', keys);
  window.removeEventListener('resize', onResize);
});
</script>

<style scoped>
.rp-head { display: flex; flex-wrap: wrap; align-items: center; gap: 14px; padding: 16px 0 0; }
.rp-titles { flex: 1 1 320px; min-width: 0; }
.rp-titles .lead { margin: 2px 0 0; color: var(--muted); font-size: 13px; }
.rp-actions { gap: 8px; flex-wrap: wrap; }
.rp-top { display: grid; grid-template-columns: minmax(0, 1fr) minmax(240px, 300px); gap: 16px; align-items: start; }
.rp-stage { border: 1px solid var(--line); border-radius: var(--radius); overflow: hidden; background: var(--panel-2); min-width: 0; }
.rp-view { position: relative; }
.rp-map { width: 100%; height: auto; display: block; }
.rp-over { position: absolute; z-index: 2; }
.rp-tl { left: 12px; top: 12px; }
.rp-tr { right: 12px; top: 12px; padding: 6px 12px; border: 1px solid var(--line); border-radius: 6px; background: var(--panel); }
.rp-tr2 { right: 12px; top: 52px; padding: 4px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--panel); }
.rp-bl { left: 12px; bottom: 12px; }
.rp-br { right: 12px; bottom: 12px; padding: 4px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--panel); display: flex; align-items: center; gap: 6px; }
.rp-seg { background: var(--panel); }
.rp-floors { display: flex; flex-direction: column; gap: 4px; }
.rp-floors button { height: 32px; padding: 0 10px; font: 12px var(--mono); text-transform: uppercase; letter-spacing: 0.06em; justify-content: flex-start; background: var(--panel); }
.rp-floors button[aria-pressed='true'], .rp-filters button[aria-pressed='true'], .rp-player[aria-pressed='true'] { background: var(--accent-soft); border-color: var(--accent); color: var(--text); }
.rp-cut { display: flex; align-items: center; gap: 8px; padding: 6px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--panel); }
.rp-transport { display: flex; flex-direction: column; gap: 8px; padding: 10px 14px 12px; border-top: 1px solid var(--line); background: var(--panel); }
.rp-line { width: 100%; height: 40px; display: block; cursor: pointer; touch-action: none; }
.rp-line:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; border-radius: 4px; }
.rp-track { fill: var(--line); }
.rp-round { fill: var(--line-2); }
.rp-done { fill: var(--accent); opacity: 0.45; }
.rp-tick.kill { fill: var(--bad); }
.rp-tick.flag { fill: var(--warn); }
.rp-tick.round { fill: var(--text); }
.rp-head-mark { fill: var(--text); }
.rp-controls { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; }
.rp-play { min-width: 48px; }
.rp-clock { font-size: 14px; }
.rp-legend { display: inline-flex; flex-wrap: wrap; gap: 12px; align-items: center; }
.rp-legend i, .rp-mark { display: inline-block; width: 8px; height: 8px; border-radius: 2px; flex: none; }
.kill { background: var(--bad); }
.death { background: var(--muted); }
.flag { background: var(--warn); }
.round { background: var(--text); }
.rp-players { display: flex; flex-direction: column; gap: 14px; }
.rp-team { display: flex; flex-direction: column; gap: 4px; }
.rp-team-head { display: flex; justify-content: space-between; }
.rp-player { display: flex; align-items: center; gap: 10px; height: auto; min-height: 46px; padding: 4px 10px; text-align: left; font-weight: 400; justify-content: flex-start; }
.rp-player-text { display: flex; flex-direction: column; line-height: 1.35; }
.rp-player-text > * { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.rp-dot { width: 11px; height: 11px; border-radius: 50%; border: 2px solid; flex: none; }
.rp-tabs { margin: 0 0 4px; padding: 0; }
.rp-tabs button { border: 0; border-bottom: 2px solid transparent; border-radius: 0; background: none; color: var(--muted); padding: 9px 12px; height: auto; font-size: 13.5px; }
.rp-tabs button[aria-selected='true'] { color: var(--text); border-bottom-color: var(--accent); font-weight: 600; }
.rp-filters { display: flex; flex-wrap: wrap; gap: 6px; padding: 10px 0; }
.rp-filters button { height: 32px; padding: 0 12px; font-size: 12.5px; }
.rp-feed { list-style: none; margin: 0; padding: 0; display: grid; grid-template-columns: repeat(auto-fill, minmax(380px, 1fr)); gap: 2px 20px; max-height: 480px; overflow: auto; }
.rp-feed button { width: 100%; display: flex; align-items: center; gap: 10px; text-align: left; color: var(--text); height: auto; min-height: 40px; justify-content: flex-start; font-weight: 400; }
.rp-feed button.now { background: var(--select); }
.rp-list { list-style: none; margin: 0; padding: 0; display: grid; gap: 2px; }
.rp-list button { width: 100%; text-align: left; color: var(--text); justify-content: flex-start; }
.closer { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 16px; }
.closer h3 { margin: 0 0 6px; }
.rp-files { display: flex; flex-direction: column; gap: 10px; }
.rp-delete { padding-top: 12px; border-top: 1px solid var(--line-soft); display: flex; flex-direction: column; gap: 6px; }
.chip { font: 10.5px/20px var(--mono); letter-spacing: 0.1em; text-transform: uppercase; padding: 0 7px; border-radius: 3px; background: var(--chip); }
.chip.warn { background: var(--warn-soft); color: var(--warn); }
.swatch { display: inline-block; width: 10px; height: 10px; border-radius: 50%; vertical-align: middle; }
.file { position: relative; cursor: pointer; }
.file input { position: absolute; inset: 0; opacity: 0; cursor: pointer; }
.warn-text { color: var(--warn); }
@media (max-width: 1100px) { .rp-top { grid-template-columns: minmax(0, 1fr); } }
</style>
