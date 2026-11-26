<template>
  <PageTop :title="title" :sub="sub">
    <template v-if="rec" #stats>
      <Stat :value="clock(rec.duration)" label="Recorded" :sub="rec.frames.length ? `${fmt.n(rec.frames.length)} samples` : 'no samples'" />
      <Stat :value="fmt.n(rec.pawns.size)" label="Characters" :sub="`${named} named`" />
      <Stat :value="fmt.n(rec.shots.length)" label="Shots" sub="from weapons' histories" />
      <Stat :value="fmt.n(kills.length)" label="Kills" sub="credited where seen" />
    </template>
    <RouterLink to="/sessions" class="small">← Sessions</RouterLink>
    <RouterLink v-if="!local" to="/replay/files" class="small">Open recording files</RouterLink>
    <button v-if="files.length" type="button" class="small" @click="download">{{ files.length > 1 ? `Download the ${files.length} recordings` : 'Download the recording' }}</button>
  </PageTop>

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
    <section class="panel">
      <header>
        <h2>{{ view === '3d' ? '3D' : 'Top down' }}</h2>
        <span class="small muted">{{ mapNote }}</span>
        <span class="spacer"></span>
        <div class="seg" role="group" aria-label="View">
          <button type="button" :aria-pressed="view === 'top'" @click="view = 'top'">Top down</button>
          <button type="button" :aria-pressed="view === '3d'" @click="view = '3d'">3D</button>
        </div>
      </header>
      <div class="viewer">
        <canvas v-show="view === 'top'" ref="canvas" class="map" :width="size.w" :height="size.h" role="img" :aria-label="`Characters at ${clock(t)}`"></canvas>
        <Replay3D v-if="view === '3d'" :rec="rec" :map="map" :t="t" :cut="cutOn ? cut : Infinity" :follow="follow" />
        <div v-if="view === '3d'" class="controls">
          <label class="small nowrap"><input v-model="cutOn" type="checkbox" /> Cut away above</label>
          <input v-model.number="cut" :disabled="!cutOn" type="range" :min="cutRange[0]" :max="cutRange[1]" step="10" aria-label="Height cut away above" />
          <span class="mono small nowrap">{{ Math.round(cut) }}</span>
          <label class="small">Follow
            <select v-model="follow">
              <option :value="null">nobody (drag to look around)</option>
              <option v-for="p in table" :key="p.id" :value="p.id">{{ p.name || `#${p.id}` }}</option>
            </select>
          </label>
        </div>
        <div class="controls">
          <label class="small file">{{ map ? 'Another map file…' : 'Load the map file…' }}
            <input type="file" accept=".femg" @change="loadMap" />
          </label>
          <button type="button" @click="toggle">{{ playing ? 'Pause' : 'Play' }}</button>
          <label class="small">Speed
            <select v-model.number="speed">
              <option v-for="s in [0.25, 0.5, 1, 2, 4, 8]" :key="s" :value="s">{{ s }}×</option>
            </select>
          </label>
          <input v-model.number="t" class="scrub" type="range" min="0" :max="rec.duration" step="100" aria-label="Time in the recording" />
          <span class="mono small nowrap">{{ clock(t) }} / {{ clock(rec.duration) }}</span>
        </div>
        <div v-if="view === 'top' && rec.box && rec.box.z1 - rec.box.z0 > 300" class="controls">
          <label class="small nowrap">Heights {{ Math.round(zFrom) }} to {{ Math.round(zTo) }}</label>
          <input v-model.number="zFrom" type="range" :min="rec.box.z0" :max="rec.box.z1" step="10" aria-label="Lowest height shown" />
          <input v-model.number="zTo" type="range" :min="rec.box.z0" :max="rec.box.z1" step="10" aria-label="Highest height shown" />
          <span class="small muted">others dimmed: one floor at a time</span>
        </div>
      </div>
    </section>

    <section class="panel">
      <header><h2>Characters</h2><span class="small muted">{{ rec.merged ? `${rec.merged} players' recordings together: each player from their own where there is one` : `as ${rec.header.recorder || 'the recording player'}'s game saw them` }}</span></header>
      <p v-if="missing.length" class="small warn-text">Not here: {{ missing.join('; ') }}</p>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Who</th><th>Character</th><th>Team</th><th v-if="rec.sources">From</th><th>Shots</th><th>Deaths</th><th>Kills</th><th>Fastest (units/s)</th></tr></thead>
          <tbody>
            <tr v-for="p in table" :key="p.id">
              <td><span class="swatch" :style="{ background: colour(p) }"></span> <b>{{ p.name || `#${p.id}` }}</b></td>
              <td class="small">{{ p.class }}</td>
              <td class="small">{{ p.team < 0 ? '?' : p.team }}</td>
              <td v-if="rec.sources" class="small">{{ sourceText(rec.sources.get(p.id)) }}</td>
              <td>{{ p.shots }}</td>
              <td>{{ p.deaths }}</td>
              <td>{{ p.kills }}</td>
              <td>{{ Math.round(p.fastest) }}</td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>

    <section class="panel">
      <header><h2>Look closer</h2><span class="small muted">each character's most, largest first: numbers to check, not verdicts</span></header>
      <div class="closer">
        <div v-for="[label, unit, list] in closer" :key="label">
          <h3 class="small">{{ label }}</h3>
          <div v-if="!list.length" class="small muted">none recorded</div>
          <ul v-else class="feed">
            <li v-for="x in list" :key="x.id"><button type="button" class="ghost small" @click="seek(x.t)"><span class="mono">{{ clock(x.t) }}</span> {{ nameOf(x.id) }}: {{ Math.round(x.value) }} {{ unit }}</button></li>
          </ul>
        </div>
      </div>
    </section>

    <section class="panel">
      <header><h2>What happened</h2><span class="small muted">click one to go there</span></header>
      <div v-if="!feed.length" class="empty">No rounds, deaths or kills recorded.</div>
      <ul v-else class="feed">
        <li v-for="(e, i) in feed" :key="i"><button type="button" class="ghost small" @click="seek(e.t)"><span class="mono">{{ clock(e.t) }}</span> {{ e.text }}</button></li>
      </ul>
    </section>
  </template>
  <section v-if="!local" class="panel">
    <header><h2>Delete this recording</h2><span class="small muted">when it's no longer needed for fair play reviews</span></header>
    <div class="row">
      <button v-if="!confirmDelete" class="small danger" type="button" :disabled="deletingRec" @click="confirmDelete = true">Delete this recording…</button>
      <template v-else>
        <button class="small danger" type="button" :disabled="deletingRec" @click="deleteRecording">Yes, delete it</button>
        <button class="small" type="button" :disabled="deletingRec" @click="confirmDelete = false">Keep it</button>
      </template>
      <span class="small muted">{{ deletedRec }}</span>
    </div>
  </section>
</template>

<script setup>
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useRoute } from 'vue-router';
import PageTop from '../components/PageTop.vue';
import Replay3D from '../components/Replay3D.vue';
import Stat from '../components/Stat.vue';
import { api, ApiError } from '../lib/api.js';
import { fmt } from '../lib/fmt.js';
import { keepMap, keptMap, mapFile, readMap, sameMap } from '../lib/mapgeo.js';
import { findings, frameAt, index, merge, readRecording } from '../lib/replay.js';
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
const feed = computed(() =>
  (rec.value?.events || [])
    .map(e => {
      if (e.kind === 'round') return { t: e.t, text: `Round: ${e.state.replace(/^RoundState_|^CoopMissionState_/, '') || 'none'}` };
      if (e.kind === 'death') return { t: e.t, text: `${nameOf(e.id)} died` };
      if (e.kind === 'kill') return { t: e.t, text: `${nameOf(e.killer)} killed ${nameOf(e.victim)}` };
      return null;
    })
    .filter(Boolean),
);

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
  window.scrollTo({ top: 0, behavior: 'smooth' });
}
const keys = e => {
  if (e.code === 'Space' && !['INPUT', 'SELECT', 'BUTTON', 'TEXTAREA'].includes(document.activeElement?.tagName)) {
    e.preventDefault();
    toggle();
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
    g.fillStyle = css('--text');
    g.fillText(who.name || `#${c.id}`, x + 9, y - 8);
  }
  g.globalAlpha = 1;
}

watch([t, zFrom, zTo, size, map], () => draw());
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
.viewer { display: grid; gap: 10px; }
.map { width: 100%; height: auto; border-radius: var(--radius); border: 1px solid var(--line); }
.spacer { flex: 1 1 auto; }
.warn-text { color: var(--warn); }
.seg { display: inline-flex; gap: 4px; }
.seg button[aria-pressed='true'] { background: var(--accent-soft); color: var(--text); }
.file { position: relative; cursor: pointer; text-decoration: underline; }
.file input { position: absolute; inset: 0; opacity: 0; cursor: pointer; }
.controls { display: flex; flex-wrap: wrap; align-items: center; gap: 10px; }
.scrub { flex: 1 1 240px; min-width: 0; }
.swatch { display: inline-block; width: 10px; height: 10px; border-radius: 50%; vertical-align: middle; }
.closer { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 16px; }
.closer h3 { margin: 0 0 6px; }
.feed { list-style: none; margin: 0; padding: 0; display: grid; gap: 2px; max-height: 360px; overflow: auto; }
.feed button { width: 100%; text-align: left; color: var(--text); }
</style>
