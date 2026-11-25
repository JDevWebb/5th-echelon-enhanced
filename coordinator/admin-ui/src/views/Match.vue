<template>
  <PageTop :title="title" :sub="sub">
    <template v-if="stays.length" #stats>
      <Stat :value="fmt.n(people.length)" label="Players" sub="in it at some point" />
      <Stat :value="dur(span.to - span.from) || '<1 s'" label="Lasted" :sub="stillOpen ? 'still going' : 'from first to last'" />
      <Stat :value="fmt.n(trouble)" label="Trouble" :tone="trouble ? 'warn' : ''" sub="removals, drops and restarts" />
    </template>
    <RouterLink v-if="replay" :to="replay.to" class="small">Replay the whole match ({{ replay.count }} recording{{ replay.count === 1 ? '' : 's' }})</RouterLink>
    <RouterLink :to="'/sessions'" class="small">← Sessions</RouterLink>
  </PageTop>
  <div v-if="error && !data" class="panel"><p class="err">{{ error }}</p></div>
  <div v-else-if="!data" class="empty">Loading…</div>
  <section v-if="results?.lines?.length" class="panel">
    <header><h2>Results</h2><span class="small muted">as each player's game wrote its stats</span></header>
    <p v-for="c in results.checks" :key="c" class="small warn">Doesn't add up: {{ c }} (report only: every number comes from a player's game).</p>
    <div class="table-wrap">
      <table>
        <thead><tr><th>Player</th><th class="r">Score</th><th class="r">Kills</th><th class="r">Deaths</th><th class="r">Assists</th><th class="r">Accuracy</th><th class="r">Headshots</th><th>Won</th><th class="r">Time</th></tr></thead>
        <tbody>
          <tr v-for="l in results.lines" :key="l.player">
            <td><b>{{ l.name || `#${l.player}` }}</b><span v-if="l.writes > 1" class="small muted"> ({{ l.writes }} writes)</span></td>
            <td class="r">{{ fmt.n(l.result.score) }}</td>
            <td class="r">{{ fmt.n(l.result.kills) }}</td>
            <td class="r">{{ fmt.n(l.result.deaths) }}</td>
            <td class="r">{{ fmt.n(l.result.assists) }}</td>
            <td class="r">{{ l.result.shots ? fmt.pct((l.result.hits || 0) / l.result.shots * 100) : '–' }}</td>
            <td class="r">{{ fmt.n(l.result.headshots) }}</td>
            <td>{{ l.result.wins ? 'won' : l.result.losses ? 'lost' : l.result.ties ? 'tied' : '–' }}</td>
            <td class="r">{{ l.result.time ? dur(l.result.time) : '–' }}</td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
  <section v-if="results?.rounds?.length" class="panel">
    <header><h2>Rounds</h2><span class="small muted">as the host's game read each one's end</span></header>
    <div class="table-wrap">
      <table>
        <thead><tr><th>Round</th><th>Ended</th><th>Winner</th><th class="r">Hacks</th><th class="r">Score</th></tr></thead>
        <tbody>
          <tr v-for="(r, i) in results.rounds" :key="r.at">
            <td>{{ r.round ?? i + 1 }}{{ r.rounds ? ` of ${r.rounds}` : '' }}</td>
            <td class="small">{{ time(r.at) }}</td>
            <td>{{ r.winner_team != null && r.winner_team >= 0 ? `team ${r.winner_team}` : r.winner_player != null && r.winner_player >= 0 ? `player ${r.winner_player}` : '–' }}</td>
            <td class="r">{{ r.hacks ?? '–' }}</td>
            <td class="r">{{ r.score ?? '–' }}</td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
  <div v-if="!stays.length && data" class="panel"><div class="empty">Nothing on record for this match.</div></div>
  <section v-if="stays.length" class="panel">
    <header><h2>What happened</h2><span class="small muted">every player's side, in order</span></header>
    <div class="table-wrap">
      <table>
        <thead><tr><th>When</th><th>Who</th><th>What</th></tr></thead>
        <tbody>
          <tr v-for="(row, i) in rows" :key="i">
            <td class="small muted nowrap">{{ time(row.at) }}</td>
            <td class="nowrap"><b>{{ row.name }}</b></td>
            <td><span class="dot" :class="row.cls"></span> {{ row.text }}</td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
  <section v-if="since" class="panel">
    <header><h2>Delete this match</h2><span class="small muted">when it's no longer needed for fair play reviews or the network</span></header>
    <p class="small muted">Deletes its players, results, rounds and recordings here and in R2, and asks its server to delete its history. Players keep the match hours it gave them. This can't be undone.</p>
    <div class="row">
      <button v-if="!confirming" class="small danger" type="button" :disabled="deleting" @click="confirming = true">Delete this match…</button>
      <template v-else>
        <button class="small danger" type="button" :disabled="deleting" @click="deleteMatch">Yes, delete it</button>
        <button class="small" type="button" :disabled="deleting" @click="confirming = false">Keep it</button>
      </template>
      <span class="small" :class="deleteError ? 'err' : 'muted'">{{ deleteError || deleted }}</span>
    </div>
  </section>
</template>

<script setup>
import { computed, ref } from 'vue';
import PageTop from '../components/PageTop.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { useLoad } from '../lib/data.js';
import { fmt } from '../lib/fmt.js';
import { dur, endClass, endText, markClass, netText, roomKind, stayTitle, where } from '../lib/stays.js';

const props = defineProps({ server: { type: String, required: true }, room: { type: String, required: true }, since: { type: String, default: '0' } });
const room = computed(() => Number(props.room));
const since = computed(() => Number(props.since) || 0);

// A match's events lie within its life: from when it was made (a day back when not known)
// to now, at most a week.
const { data, error } = useLoad(() => {
  const to = Math.floor(Date.now() / 1000);
  const from = since.value ? Math.max(since.value - 60, to - 7 * 86400) : to - 86400;
  return api('GET', `/sessions?${new URLSearchParams({ server: props.server, from: String(from), to: String(to) })}`);
}, () => [props.server, props.room, props.since]);

// Its results (0.5.6's RP5), kept for good: none for a match before 0.5.6.
const { data: results } = useLoad(
  () => (since.value ? api('GET', `/match-results/${encodeURIComponent(props.server)}/${room.value}/${since.value}`) : Promise.resolve(null)),
  () => [props.server, props.room, props.since],
  { refresh: false },
);

const inRoom = r => r.room === room.value && (!since.value || !r.since || r.since === since.value);
const stays = computed(() => (data.value?.players || []).flatMap(p => p.rooms.filter(inRoom).map(r => ({ ...r, name: p.name, player: p }))));
const people = computed(() => [...new Set(stays.value.map(s => s.name))]);
const span = computed(() => ({ from: Math.min(...stays.value.map(s => s.from)), to: Math.max(...stays.value.map(s => s.to)) }));
const stillOpen = computed(() => stays.value.some(s => s.end?.how === 'still'));
const trouble = computed(() => stays.value.filter(s => ['removed', 'dropped', 'restarted'].includes(s.end?.how)).length);
const first = computed(() => [...stays.value].sort((a, b) => a.from - b.from)[0]);
const title = computed(() => {
  const r = first.value;
  if (!r) return 'A match';
  return r.kind === 'match' ? where(data.value?.labels, r) || 'A match' : 'A party';
});
const sub = computed(() => {
  const r = first.value;
  if (!r) return '';
  const host = r.host ? r.name : r.host_name;
  return `${roomKind(r).replace(/^./, c => c.toUpperCase())}${host ? `, hosted by ${host}` : ''} · room ${props.room} on ${props.server}`;
});
// The players' match recordings: each sent after they left (the recording ends then), so
// any from joining until 15 minutes after leaving, one a player.
const replay = computed(() => {
  const found = new Map();
  for (const s of stays.value) {
    for (const m of s.player.marks) {
      if (m.kind === 'recording' && m.recording && m.at >= s.from && m.at <= s.to + 900 && !found.has(s.player.player)) {
        found.set(s.player.player, { server: s.player.server, player: s.player.player, id: m.recording });
      }
    }
  }
  const list = [...found.values()];
  if (!list.length) return null;
  const [first, ...rest] = list;
  const others = rest.map(r => `${r.server}~${r.player}~${r.id}`).join(',');
  return { count: list.length, to: { path: `/replay/${first.server}/${first.player}/${first.id}`, query: others ? { with: others } : {} } };
});
// Retention (0.5.7): an admin deletes a match that's no longer needed.
const confirming = ref(false);
const deleting = ref(false);
const deleted = ref('');
const deleteError = ref('');
async function deleteMatch() {
  deleting.value = true;
  deleteError.value = '';
  try {
    const d = await api('DELETE', `/matches/${encodeURIComponent(props.server)}/${room.value}/${since.value}`);
    deleted.value = `Deleted, with ${d.recordings} recording${d.recordings === 1 ? '' : 's'}.` + (d.left_in_r2?.length ? ` ${d.left_in_r2.length} still in R2: the coordinator's R2 key can't delete (delete them in the dashboard).` : '');
    confirming.value = false;
  } catch (e) {
    deleteError.value = e.message;
  } finally {
    deleting.value = false;
  }
}
const time = t => new Date(t * 1000).toLocaleString(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit' });

// Every player's joins and leaves, and what they went through meanwhile.
const rows = computed(() => {
  const labels = data.value?.labels;
  const out = [];
  for (const s of stays.value) {
    out.push({ at: s.from, name: s.name, text: `${stayTitle(labels, s, { map: false })}${netText(s.net) ? ' · ' + netText(s.net) : ''}`, cls: 'ok' });
    if (s.end?.how !== 'still') out.push({ at: s.to, name: s.name, text: endText(s), cls: endClass(s) });
    for (const m of s.player.marks) {
      if (m.at >= s.from - 5 && m.at <= s.to + 60 && m.kind !== 'search') out.push({ at: m.at, name: s.name, text: m.text, cls: markClass(m) });
    }
  }
  const seen = new Set();
  return out
    .sort((a, b) => a.at - b.at)
    .filter(r => {
      const k = `${r.at}|${r.name}|${r.text}`;
      return !seen.has(k) && seen.add(k);
    });
});
</script>

<style scoped>
.nowrap { white-space: nowrap; }
</style>
