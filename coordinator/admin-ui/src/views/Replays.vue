<template>
  <PageTop title="Replays" sub="Every recorded match, newest first, its players' recordings put together. Open one to watch it.">
    <RouterLink class="btn" to="/replay/files">Open .fer files…</RouterLink>
  </PageTop>

  <section class="panel">
    <form class="replay-filters" role="search" @submit.prevent="search">
      <label class="grow"><span class="sr-only">Player</span><input v-model.trim="f.player" type="search" placeholder="A player in the match (name or account #)" /></label>
      <label><span class="sr-only">Map</span>
        <select v-model="f.map">
          <option value="">All maps</option>
          <option v-for="l in maps" :key="l.id" :value="String(l.id)">{{ l.name }}</option>
        </select>
      </label>
      <div class="seg" role="group" aria-label="Period">
        <button v-for="[d, label] in PERIODS" :key="d" type="button" :aria-pressed="String(f.days === d)" @click="f.days = d; search()">{{ label }}</button>
      </div>
      <button type="submit" class="btn">Search</button>
    </form>
  </section>

  <div v-if="error && !data" class="panel"><p class="err">{{ error }}</p></div>
  <div v-else-if="!data" class="panel"><div class="empty">Loading…</div></div>
  <div v-else-if="!list.length" class="panel"><div class="empty">No recorded matches with this choice.</div></div>
  <template v-else>
    <div class="replay-grid">
      <article v-for="m in list" :key="`${m.server}-${m.room}-${m.since}`" class="replay-card">
        <RouterLink class="replay-open" :to="openLink(m)" :aria-label="`Watch ${mapName(m)}, ${fmt.when(m.since)}`">
          <span class="replay-band" aria-hidden="true"><span>{{ mapName(m) }}</span></span>
          <span class="replay-body">
            <span class="replay-title"><b>{{ mapName(m) }}</b><span class="mono small muted">{{ fmt.dur((m.ended_at || m.last_at) - m.since) }}</span></span>
            <span class="small muted">{{ fmt.when(m.since) }} · {{ roomKind({ ...m, kind: 'match' }) }}{{ m.host_name ? ` · host ${m.host_name}` : '' }}</span>
            <span class="small replay-players">{{ m.players.map(p => p.name || `#${p.player}`).join(', ') }}</span>
            <span class="replay-chips">
              <span class="chip">{{ m.recordings }} of {{ m.players.length }} recorded</span>
              <span v-if="m.results" class="chip">results</span>
              <span v-if="!m.under_way" class="chip warn">never under way</span>
            </span>
          </span>
        </RouterLink>
        <RouterLink class="small replay-details" :to="`/match/${m.server}/${m.room}/${m.since}`">Match details →</RouterLink>
      </article>
    </div>
    <div v-if="data.next" class="row end"><button type="button" class="btn" @click="older">Older matches</button></div>
  </template>
</template>

<script setup>
// Replays (the admin redesign, 0.5.7): recorded matches as cards (GET /api/matches with
// recordings), each opening the whole match's replay: the first recording, with the others in
// `?with=` for the viewer to merge.
import { computed, reactive, ref } from 'vue';
import PageTop from '../components/PageTop.vue';
import { api } from '../lib/api.js';
import { useLoad } from '../lib/data.js';
import { fmt } from '../lib/fmt.js';
import { roomKind, where } from '../lib/stays.js';

const PERIODS = [[7, '7 days'], [30, '30 days'], [90, '90 days']];
const f = reactive({ player: '', map: '', days: 7 });
const asked = ref({ ...f, before: null });
const { data, error } = useLoad(() => {
  const q = asked.value;
  const now = Math.floor(Date.now() / 1000);
  const p = new URLSearchParams({ from: String(now - q.days * 86400), to: String(now + 60), recordings: 'true' });
  if (q.player) p.set('player', q.player);
  if (q.map) p.set('map', q.map);
  if (q.before) p.set('before', String(q.before));
  return api('GET', `/matches?${p}`);
}, () => asked.value, { refresh: false });

const list = computed(() => (data.value?.matches || []).filter(m => (m.recording_list || []).length));
const maps = computed(() => (data.value?.labels || []).filter(l => l.kind === 'map').sort((a, b) => a.name.localeCompare(b.name)));
const mapName = m => where(data.value?.labels, m) || 'A match';
function openLink(m) {
  const [first, ...rest] = m.recording_list;
  const others = rest.map(r => `${m.server}~${r.player}~${r.id}`).join(',');
  return { path: `/replay/${encodeURIComponent(m.server)}/${first.player}/${first.id}`, query: others ? { with: others } : {} };
}
function search() {
  asked.value = { ...f, before: null };
}
function older() {
  asked.value = { ...asked.value, before: data.value.next };
}
</script>

<style scoped>
.replay-filters { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; }
.replay-filters input { width: 100%; }
.replay-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(320px, 1fr)); gap: 14px; }
.replay-card { display: flex; flex-direction: column; border: 1px solid var(--line); border-radius: var(--radius); background: var(--panel); overflow: hidden; }
.replay-card:hover { border-color: var(--line-2); }
.replay-open { display: flex; flex-direction: column; color: var(--text); text-decoration: none; }
.replay-open:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
.replay-band {
  height: 64px; display: flex; align-items: flex-end; padding: 10px 14px;
  background-color: var(--panel-2); border-bottom: 1px solid var(--line);
  background-image: repeating-linear-gradient(90deg, transparent 0 23px, var(--line-soft) 23px 24px), repeating-linear-gradient(0deg, transparent 0 23px, var(--line-soft) 23px 24px);
  font: 700 20px/1 var(--display); text-transform: uppercase; letter-spacing: 0.04em; color: var(--faint);
}
.replay-body { display: flex; flex-direction: column; gap: 5px; padding: 12px 14px 8px; }
.replay-title { display: flex; justify-content: space-between; gap: 8px; align-items: baseline; }
.replay-title b { font-size: 15px; }
.replay-players { line-height: 1.4; }
.replay-chips { display: flex; flex-wrap: wrap; gap: 6px; padding-top: 2px; }
.chip { font: 10.5px/20px var(--mono); letter-spacing: 0.1em; text-transform: uppercase; padding: 0 7px; border-radius: 3px; background: var(--chip); }
.chip.warn { background: var(--warn-soft); color: var(--warn); }
.replay-details { padding: 0 14px 12px; }
.sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); }
</style>
