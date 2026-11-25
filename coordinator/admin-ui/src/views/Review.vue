<template>
  <PageTop title="Data review" sub="Match data, replays and play time are kept only for fair play reviews and to improve the network, and deleted when no longer needed. Every three months, look through the matches older than a year: delete the ones nobody needs, keep the rest, and note the review.">
    <template #stats>
      <Stat :value="data ? (data.due ? 'Due' : 'Done') : '–'" label="This quarter's review" :tone="data?.due ? 'warn' : 'ok'" :sub="data?.last_review ? `last ${fmt.ago(data.last_review)} by ${data.last_by}` : 'never done'" />
      <Stat :value="data ? fmt.n(data.older) : '–'" label="Matches older than a year" />
    </template>
  </PageTop>
  <div v-if="error" class="panel"><div class="empty">{{ error }}</div></div>
  <section class="panel">
    <header class="row between">
      <h2>Matches older than a year</h2>
      <span class="small muted">oldest first; open one to look before deleting</span>
    </header>
    <div v-if="!data" class="empty">Loading…</div>
    <div v-else-if="!data.matches.length" class="empty">None: nothing is older than a year yet.</div>
    <div v-else class="table-wrap">
      <table>
        <thead><tr><th><input type="checkbox" :checked="allPicked" aria-label="Pick all" @change="pickAll($event.target.checked)" /></th><th>Match</th><th>Ended</th><th class="r">Players</th><th class="r">Recordings</th></tr></thead>
        <tbody>
          <tr v-for="m in data.matches" :key="key(m)">
            <td><input v-model="picked" type="checkbox" :value="key(m)" :aria-label="`Pick room ${m.room}`" /></td>
            <td><RouterLink :to="`/match/${m.server}/${m.room}/${m.since}`">{{ m.mode || 'Match' }}{{ m.host_name ? `, hosted by ${m.host_name}` : '' }}</RouterLink><div class="small muted">room {{ m.room }} on {{ m.server }}</div></td>
            <td class="nowrap">{{ m.ended_at ? fmt.when(m.ended_at) : '–' }}</td>
            <td class="r">{{ fmt.n(m.players) }}</td>
            <td class="r">{{ fmt.n(m.recordings) }}</td>
          </tr>
        </tbody>
      </table>
    </div>
    <div v-if="data?.matches.length" class="row">
      <button v-if="!confirming" class="small danger" type="button" :disabled="busy || !picked.length" @click="confirming = true">Delete {{ picked.length }} picked…</button>
      <template v-else>
        <button class="small danger" type="button" :disabled="busy" @click="deletePicked">Yes, delete {{ picked.length }}</button>
        <button class="small" type="button" :disabled="busy" @click="confirming = false">Keep them</button>
      </template>
      <span class="small muted">{{ progress }}</span>
    </div>
  </section>
  <section class="panel">
    <header><h2>Note the review</h2></header>
    <form class="row" @submit.prevent="noteDone">
      <input v-model="note" class="grow" maxlength="500" placeholder="What was decided, e.g. 12 matches deleted, the rest kept for open reports" />
      <button class="primary small" type="submit" :disabled="busy">Review done</button>
    </form>
    <p class="small muted">Kept in the audit log with who and when. Deleting a player (Players › Delete) takes their data with them; recordings other players' games made that show them are kept for reviewing those players.</p>
  </section>
</template>

<script setup>
// The quarterly data review (retention, 0.5.7; the user's choice of 26 Nov 2026): retention.rs.
import { computed, onMounted, ref } from 'vue';
import PageTop from '../components/PageTop.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { fmt } from '../lib/fmt.js';

const data = ref(null);
const error = ref('');
const picked = ref([]);
const busy = ref(false);
const confirming = ref(false);
const progress = ref('');
const note = ref('');
const key = m => `${m.server}/${m.room}/${m.since}`;
const allPicked = computed(() => !!data.value?.matches.length && picked.value.length === data.value.matches.length);
const pickAll = on => { picked.value = on ? data.value.matches.map(key) : []; };

async function load() {
  try {
    data.value = await api('GET', '/retention/review');
  } catch (e) {
    error.value = e.message;
  }
}

async function deletePicked() {
  busy.value = true;
  error.value = '';
  let done = 0;
  let left = 0;
  try {
    for (const k of picked.value) {
      const [server, room, since] = k.split('/');
      const d = await api('DELETE', `/matches/${encodeURIComponent(server)}/${room}/${since}`);
      done += 1;
      left += d.left_in_r2?.length || 0;
      progress.value = `Deleted ${done} of ${picked.value.length}…`;
    }
    progress.value = `Deleted ${done}.` + (left ? ` ${left} recordings are still in R2: the coordinator's R2 key can't delete them.` : '');
    note.value = note.value || `${done} matches deleted`;
    picked.value = [];
  } catch (e) {
    error.value = e.message;
  } finally {
    confirming.value = false;
    busy.value = false;
    await load();
  }
}

async function noteDone() {
  busy.value = true;
  try {
    await api('POST', '/retention/review', { note: note.value });
    note.value = '';
    await load();
  } catch (e) {
    error.value = e.message;
  } finally {
    busy.value = false;
  }
}

onMounted(load);
</script>

<style scoped>
.between { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.grow { flex: 1 1 200px; min-width: 0; }
.nowrap { white-space: nowrap; }
</style>
