<template>
  <PageTop title="Beta" sub="Players ask to join a beta from the launcher. Approve them here: members get the beta's builds and its test server. A full beta keeps a waiting list, and a freed place is offered to the first in line for 7 days.">
    <template #stats>
      <Stat :value="current ? `${current.active}/${current.capacity}` : '–'" label="Members" />
      <Stat :value="current ? fmt.n(current.pending) : '–'" label="Waiting for you" :tone="current?.pending ? 'info' : ''" />
      <Stat :value="current ? fmt.n(current.waiting + current.offered) : '–'" label="In line" />
    </template>
    <div class="seg" role="group" aria-label="Beta">
      <button v-for="p in programmes" :key="p.id" type="button" :aria-pressed="String(pid === p.id)" @click="pick(p.id)">
        {{ p.name }}<span v-if="p.pending + (p.feedback || 0)" class="pill info">{{ p.pending + (p.feedback || 0) }}</span>
      </button>
      <button type="button" :aria-pressed="String(pid === NEW)" @click="pick(NEW)">New beta</button>
    </div>
  </PageTop>

  <div v-if="error" class="panel"><div class="empty">{{ error }}</div></div>

  <section v-if="pid" class="panel">
    <header><h2>{{ pid === NEW ? 'New beta' : 'Settings' }}</h2></header>
    <form class="settings" @submit.prevent="save">
      <label>Id <input v-model.trim="form.id" :disabled="pid !== NEW" maxlength="32" placeholder="dedicated" required /></label>
      <label>Name <input v-model="form.name" maxlength="60" placeholder="Dedicated host" required /></label>
      <label class="wide">What the launcher shows <textarea v-model="form.description" maxlength="1000" rows="3" placeholder="What testing it involves" /></label>
      <label>State
        <select v-model="form.state">
          <option value="open">Open: takes requests</option>
          <option value="closed">Closed: no new requests</option>
          <option value="ended">Ended: members back to normal play</option>
        </select>
      </label>
      <label>Places <input v-model.number="form.capacity" type="number" min="0" max="1000" /></label>
      <label>Test server
        <select v-model="form.server_id">
          <option value="">None yet</option>
          <option v-for="sv in servers" :key="sv.id" :value="sv.id">{{ serverName(sv) }}</option>
        </select>
      </label>
      <div class="row">
        <button class="primary small" type="submit" :disabled="busy">Save</button>
        <span class="small muted">{{ saved }}</span>
      </div>
    </form>
    <form v-if="pid !== NEW" class="settings" @submit.prevent="saveSwitches">
      <label class="wide">Switches for the test server's host, one <span class="mono">name = value</span> a line (read at each room's start; noted with its matches)
        <textarea v-model="switchText" rows="3" placeholder="referee = on&#10;timeout_s = 30" />
      </label>
      <div class="row">
        <button class="small" type="submit" :disabled="busy">Save switches</button>
        <span class="small muted">{{ switchesSaved }}</span>
      </div>
    </form>
  </section>

  <div v-if="pid && pid !== NEW" class="grid split">
    <section class="panel">
      <header class="row between">
        <h2>Requests</h2>
        <div class="seg" role="group" aria-label="Show">
          <button v-for="[id, label] in REQUEST_FILTERS" :key="id" type="button" :aria-pressed="String(rfilter === id)" @click="rfilter = id">{{ label }}</button>
        </div>
      </header>
      <div v-if="!requests" class="empty">Loading…</div>
      <div v-else-if="!requests.length" class="empty">{{ rfilter === 'pending' ? 'Nothing waiting. Players ask from the launcher\'s Settings › Beta testing.' : 'None.' }}</div>
      <ul v-else class="cards">
        <li v-for="q in requests" :key="q.id" class="card">
          <div class="row between">
            <b>{{ q.name }}</b>
            <span class="row tight">
              <span class="pill" :class="REQUEST_TONE[q.state]">{{ REQUEST_LABEL[q.state] || q.state }}</span>
              <span class="small muted" :title="fmt.when(q.at)">{{ fmt.ago(q.at) }}</span>
            </span>
          </div>
          <template v-if="q.answers && q.answers.why">
            <p class="why">{{ q.answers.why }}</p>
            <p class="small muted">
              {{ q.answers.dx === 'dx9' ? 'DirectX 9' : 'DirectX 11' }} · {{ q.answers.os === 'linux' ? 'Linux / Proton' : 'Windows' }}
              <template v-if="q.answers.region"> · {{ q.answers.region }}</template>
              <template v-if="q.answers.times?.length"> · plays {{ q.answers.times.join(', ') }}</template>
              <template v-if="q.answers.contact"> · {{ q.answers.contact }}</template>
              <template v-if="q.answers.credit"> · may be thanked by name</template>
            </p>
          </template>
          <p v-else class="small muted">Answers cleared (kept 90 days after a request ends).</p>
          <p v-if="q.reason" class="small">Reason: {{ q.reason }}</p>
          <p v-if="q.state === 'offered'" class="small muted">Place offered until {{ fmt.when(q.offered_until) }}.</p>
          <div v-if="q.state === 'pending'" class="row">
            <input v-model="reasons[q.id]" class="grow" maxlength="500" placeholder="Reason (needed to decline; the player sees it)" />
            <button class="primary small" type="button" :disabled="busy" @click="decide(q, true)">Approve</button>
            <button class="small" type="button" :disabled="busy || !(reasons[q.id] || '').trim()" @click="decide(q, false)">Decline</button>
          </div>
        </li>
      </ul>
    </section>

    <section class="panel">
      <header><h2>Members</h2></header>
      <div v-if="!members" class="empty">Loading…</div>
      <div v-else-if="!members.length" class="empty">No members yet.</div>
      <div v-else class="table-wrap">
        <table>
          <thead><tr><th>Player</th><th>State</th><th>Since</th><th>Last on the test server</th><th></th></tr></thead>
          <tbody>
            <tr v-for="m in members" :key="m.identity">
              <td><b>{{ m.name }}</b> <span v-if="m.lead" class="pill info">lead tester</span><div class="small muted mono">{{ short(m.identity) }}</div></td>
              <td>
                <span class="pill" :class="MEMBER_TONE[m.state]">{{ m.state }}</span>
                <div v-if="m.warned_at && m.state === 'active'" class="small warn">Warned: quiet</div>
                <div v-if="m.away_until" class="small muted">Away until {{ fmt.when(m.away_until) }}</div>
                <div v-if="m.reason" class="small muted">{{ m.reason }}</div>
              </td>
              <td class="nowrap" :title="fmt.when(m.since)">{{ fmt.ago(m.since) }}</td>
              <td class="nowrap">{{ m.last_seen ? fmt.ago(m.last_seen) : 'never' }}</td>
              <td>
                <div class="row tight">
                  <template v-if="m.state === 'active'">
                    <input v-model="reasons[m.identity]" maxlength="500" placeholder="Reason" />
                    <button class="small" type="button" :disabled="busy || !(reasons[m.identity] || '').trim()" @click="setMember(m, 'paused')">Pause</button>
                    <button class="small danger" type="button" :disabled="busy || !(reasons[m.identity] || '').trim()" @click="setMember(m, 'removed')">Remove</button>
                  </template>
                  <button v-else class="small" type="button" :disabled="busy" @click="setMember(m, 'active')">Make active</button>
                  <button v-if="m.state === 'active'" class="small" type="button" :disabled="busy" :title="'Lead testers edit known issues and what to test from the launcher, and approve no one'" @click="setLead(m, !m.lead)">{{ m.lead ? 'Not lead' : 'Make lead' }}</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>

  <div v-if="pid && pid !== NEW" class="grid split">
    <section class="panel">
      <header class="row between">
        <h2>Feedback</h2>
        <div class="seg" role="group" aria-label="Show">
          <button v-for="[id, label] in FEEDBACK_FILTERS" :key="id" type="button" :aria-pressed="String(ffilter === id)" @click="ffilter = id">{{ label }}</button>
        </div>
      </header>
      <div v-if="!feedback" class="empty">Loading…</div>
      <div v-else-if="!feedback.length" class="empty">{{ ffilter === 'open' ? 'Nothing new. Members send feedback from the launcher\'s Settings › Beta testing.' : 'None.' }}</div>
      <ul v-else class="cards">
        <li v-for="f in feedback" :key="f.id" class="card">
          <div class="row between">
            <b>{{ f.name }}</b>
            <span class="row tight">
              <span class="pill">{{ f.build ? `build ${f.build}` : 'no build yet' }}</span>
              <span class="pill" :class="f.state === 'open' ? 'info' : ''">{{ f.state }}</span>
              <span class="small muted" :title="fmt.when(f.at)">{{ fmt.ago(f.at) }}</span>
            </span>
          </div>
          <p class="why"><span v-if="f.kind === 'bug'" class="pill warn">bug</span> {{ f.text }}</p>
          <p v-if="f.kind === 'bug'" class="small muted">
            {{ CATEGORY[f.category] || f.category || 'uncategorised' }}<template v-if="f.severity"> · {{ f.severity }}</template>
            <template v-if="f.room"> · room {{ f.room }}<template v-if="f.round">, round {{ f.round }}</template></template>
            <template v-if="f.dx"> · {{ f.dx === 'dx9' ? 'DirectX 9' : 'DirectX 11' }}</template>
            <template v-if="f.files_ok === false"> · <span class="warn">files not original</span></template>
            <template v-if="f.recording"> · <RouterLink :to="{ path: `/replay/${f.server}/${f.player}/${f.recording}`, query: f.replay_at ? { t: Math.round(f.replay_at) } : {} }">Open replay here</RouterLink></template>
            <template v-else> · recording not in yet</template>
          </p>
          <p v-if="f.handled_by" class="small muted">{{ f.state }} by {{ f.handled_by }} {{ fmt.ago(f.handled_at) }}</p>
          <label v-if="testing?.issues?.length" class="small row tight">Known issue
            <select :value="f.issue || 0" :disabled="busy" @change="linkIssue(f, Number($event.target.value))">
              <option :value="0">None</option>
              <option v-for="i in testing.issues" :key="i.id" :value="i.id">{{ i.title }}</option>
            </select>
          </label>
          <div class="row">
            <input v-model="answers[f.id]" class="grow" maxlength="2000" placeholder="Answer (goes to their Support conversation)" />
            <button class="primary small" type="button" :disabled="busy || !(answers[f.id] || '').trim()" @click="handle(f, '')">Answer</button>
            <button v-if="f.state !== 'resolved'" class="small" type="button" :disabled="busy" @click="handle(f, 'resolved')">Resolved</button>
            <button v-else class="small" type="button" :disabled="busy" @click="handle(f, 'open')">Reopen</button>
          </div>
        </li>
      </ul>
    </section>

    <section class="panel">
      <header><h2>Builds</h2><span class="small muted">logs and crashes from members' games on each</span></header>
      <div v-if="!builds.length" class="empty">No build published yet (scripts/sign-beta.sh).</div>
      <div v-else class="table-wrap">
        <table>
          <thead><tr><th>Build</th><th>Published</th><th class="r">Members</th><th class="r">Logs</th><th class="r">Crashes</th></tr></thead>
          <tbody>
            <tr v-for="b in builds" :key="b.build">
              <td><b>{{ b.build }}</b> <span class="small muted">{{ b.version }}</span><div v-if="b.retired_at" class="small warn">retired</div></td>
              <td class="nowrap" :title="fmt.when(b.published_at)">{{ fmt.ago(b.published_at) }}</td>
              <td class="r">{{ fmt.n(b.members) }}</td>
              <td class="r">{{ fmt.n(b.logs) }}</td>
              <td class="r"><span :class="b.crashes && b.logs && b.crashes / b.logs > 0.2 ? 'warn' : ''">{{ fmt.n(b.crashes) }}</span></td>
            </tr>
          </tbody>
        </table>
      </div>
      <p class="small muted">A crash counts on the build of that player's last log before it, else the build handed out then. Logs are under Reports (Automatic).</p>
      <template v-if="testing?.ratings?.length">
        <h3 class="small">After-match answers</h3>
        <div class="table-wrap">
          <table>
            <thead><tr><th>Build</th><th class="r">Answers</th><th>Lag</th><th>Hits counted</th><th>Something broke</th></tr></thead>
            <tbody>
              <tr v-for="x in testing.ratings" :key="x.build">
                <td>{{ x.build }}</td><td class="r">{{ x.answers }}</td>
                <td class="small">{{ tally(x.lag) }}</td><td class="small">{{ tally(x.hits) }}</td><td class="small">{{ tally(x.broke) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </template>
    </section>
  </div>

  <div v-if="pid && pid !== NEW && testing" class="grid split">
    <section class="panel">
      <header><h2>Known issues</h2><span class="small muted">testers see the open ones in the launcher and the overlay</span></header>
      <ul v-if="testing.issues.length" class="cards">
        <li v-for="i in testing.issues" :key="i.id" class="card">
          <div class="row between"><b>{{ i.title }}</b><span class="row tight"><span class="pill" :class="i.status === 'open' ? 'warn' : 'ok'">{{ i.status }}</span><span class="small muted">from build {{ i.build || 'any' }} · {{ i.reports }} report{{ i.reports === 1 ? '' : 's' }}</span></span></div>
          <p v-if="i.workaround" class="small">{{ i.workaround }}</p>
          <p class="small muted">by {{ i.by }} {{ fmt.ago(i.updated_at) }}</p>
          <div class="row tight">
            <button v-for="st in ['open', 'fixed', 'wontfix'].filter(s => s !== i.status)" :key="st" class="small" type="button" :disabled="busy" @click="saveIssue({ ...i, status: st })">Mark {{ st }}</button>
          </div>
        </li>
      </ul>
      <form class="settings" @submit.prevent="saveIssue({ ...newIssue })">
        <label>Title <input v-model="newIssue.title" maxlength="120" required /></label>
        <label>From build <input v-model.number="newIssue.build" type="number" min="0" /></label>
        <label class="wide">Workaround <input v-model="newIssue.workaround" maxlength="500" /></label>
        <div class="row"><button class="small" type="submit" :disabled="busy">Add the known issue</button></div>
      </form>
    </section>
    <section class="panel">
      <header><h2>What to test</h2><span class="small muted">each build's checklist and how far testers got</span></header>
      <div v-if="testing.checklist.length" class="table-wrap">
        <table>
          <thead><tr><th>Build</th><th>Item</th><th class="r">Works</th><th class="r">Broken</th><th class="r">Not tried</th><th></th></tr></thead>
          <tbody>
            <tr v-for="c in testing.checklist" :key="c.id">
              <td>{{ c.build }}</td><td>{{ c.item }}</td>
              <td class="r">{{ c.works }}</td><td class="r"><span :class="c.broken ? 'warn' : ''">{{ c.broken }}</span></td><td class="r">{{ c.untried }}</td>
              <td><button class="small" type="button" :disabled="busy" @click="saveItem({ id: c.id, build: c.build, remove: true })">Remove</button></td>
            </tr>
          </tbody>
        </table>
      </div>
      <form class="settings" @submit.prevent="saveItem({ ...newItem })">
        <label>Build <input v-model.number="newItem.build" type="number" min="1" required /></label>
        <label class="wide">What to test <input v-model="newItem.item" maxlength="200" required /></label>
        <div class="row"><button class="small" type="submit" :disabled="busy">Add</button></div>
      </form>
    </section>
  </div>

  <section v-if="pid && pid !== NEW" class="panel">
    <header><h2>Trace a leaked file</h2></header>
    <p class="small muted">Each member's copy of a beta file with a mark slot carries their mark. Choose a file found outside the beta: the page reads its mark (only the mark is sent) and names who it was handed to.</p>
    <div class="row">
      <input type="file" :disabled="busy" @change="traceFile" />
      <span class="small muted">{{ traceNote }}</span>
    </div>
    <div v-if="traced" class="card">
      <template v-if="traced.found">
        <b>{{ traced.name || short(traced.identity) }}</b>
        <p class="small">Build {{ traced.build }}, {{ traced.path }}, handed out {{ fmt.when(traced.handed_out) }}. Member: {{ traced.state || 'no longer' }}.</p>
        <p class="small muted">Remove them above with the reason, then publish a new build.</p>
      </template>
      <p v-else class="small">{{ traced.why }}</p>
    </div>
  </section>
</template>

<script setup>
// The beta programme (0.5.7): each beta's settings, the requests to join it, and its members.
// The coordinator keeps them (beta.rs); approved members' launchers get the beta's builds and
// its test server, which lets only them in.
import { computed, onMounted, reactive, ref, watch } from 'vue';
import PageTop from '../components/PageTop.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { ensureOverview } from '../lib/data.js';
import { fmt, serverName } from '../lib/fmt.js';
import { live } from '../lib/live.js';

const NEW = '+new';
const REQUEST_FILTERS = [['pending', 'Waiting for you'], ['waiting', 'In line'], ['offered', 'Offered'], ['', 'All']];
const REQUEST_LABEL = { pending: 'Waiting for you', approved: 'Approved', waiting: 'In line', offered: 'Place offered', declined: 'Declined', withdrawn: 'Withdrawn', lapsed: 'Offer lapsed' };
const REQUEST_TONE = { pending: 'info', approved: 'ok', waiting: 'warn', offered: 'warn', declined: '', withdrawn: '', lapsed: '' };
const MEMBER_TONE = { active: 'ok', paused: 'warn', left: '', removed: 'bad' };
const short = id => (id ? `${id.slice(0, 4)}-${id.slice(-4)}` : '');

onMounted(() => ensureOverview().catch(() => {}));
const servers = computed(() => live.overview?.servers || []);
const programmes = ref([]);
const pid = ref('');
const current = computed(() => programmes.value.find(p => p.id === pid.value) || null);
const requests = ref(null);
const members = ref(null);
const rfilter = ref('pending');
const reasons = reactive({});
const busy = ref(false);
const error = ref('');
const saved = ref('');
const form = reactive({ id: '', name: '', description: '', state: 'closed', capacity: 20, server_id: '' });
const builds = ref([]);
const switchText = ref('');
const switchesSaved = ref('');
const feedback = ref(null);
const ffilter = ref('open');
const answers = reactive({});
const testing = ref(null);
const newIssue = reactive({ title: '', workaround: '', build: 0, status: 'open' });
const newItem = reactive({ item: '', build: 1 });
const CATEGORY = { crash: 'Crash', hits: 'Hits', movement: 'Movement', ui: 'Menus and HUD', match_flow: 'Match flow', other: 'Other' };
const tally = o => Object.entries(o || {}).map(([k, n]) => `${k} ${n}`).join(', ') || '–';
const FEEDBACK_FILTERS = [['open', 'New'], ['answered', 'Answered'], ['resolved', 'Resolved'], ['', 'All']];
const traced = ref(null);
const traceNote = ref('');

async function loadProgrammes() {
  try {
    programmes.value = (await api('GET', '/beta')).programmes;
    if (!pid.value) pick(programmes.value[0]?.id || NEW);
  } catch (e) {
    error.value = e.message;
  }
}

function pick(id) {
  pid.value = id;
  saved.value = '';
  const p = programmes.value.find(x => x.id === id);
  switchText.value = Object.entries(p?.switches || {}).map(([k, v]) => `${k} = ${v}`).join('\n');
  switchesSaved.value = '';
  Object.assign(form, p ? { id: p.id, name: p.name, description: p.description, state: p.state, capacity: p.capacity, server_id: p.server_id || '' } : { id: '', name: '', description: '', state: 'closed', capacity: 20, server_id: '' });
  loadLists();
}

async function loadLists() {
  if (!pid.value || pid.value === NEW) return;
  const id = encodeURIComponent(pid.value);
  try {
    const [r, m, b, f, tst] = await Promise.all([
      api('GET', `/beta/${id}/requests?state=${rfilter.value}`),
      api('GET', `/beta/${id}/members`),
      api('GET', `/beta/${id}/builds`),
      api('GET', `/beta/${id}/feedback?state=${ffilter.value}`),
      api('GET', `/beta/${id}/testing`),
    ]);
    testing.value = tst;
    if (b.builds[0] && !newItem.build) newItem.build = b.builds[0].build;
    requests.value = r.requests;
    members.value = m.members;
    builds.value = b.builds;
    feedback.value = f.feedback;
  } catch (e) {
    error.value = e.message;
  }
}

async function run(fn) {
  busy.value = true;
  error.value = '';
  try {
    await fn();
    await loadProgrammes();
    await loadLists();
  } catch (e) {
    error.value = e.message;
  } finally {
    busy.value = false;
  }
}

const save = () =>
  run(async () => {
    await api('POST', '/beta/programmes', { ...form, server_id: form.server_id || null });
    saved.value = 'Saved.';
    if (pid.value === NEW) pid.value = form.id;
  });
// BP18: `name = value` lines to the programme's switches.
const saveSwitches = () =>
  run(async () => {
    const switches = {};
    for (const line of switchText.value.split('\n')) {
      const [k, ...rest] = line.split('=');
      if (k && k.trim()) switches[k.trim()] = rest.join('=').trim();
    }
    await api('POST', `/beta/${encodeURIComponent(pid.value)}/switches`, { switches });
    switchesSaved.value = 'Saved: the test server has them within a minute.';
  });
const decide = (q, approve) =>
  run(async () => {
    await api('POST', `/beta/requests/${q.id}`, { approve, reason: reasons[q.id] || '' });
    delete reasons[q.id];
  });
const setMember = (m, state) =>
  run(async () => {
    await api('POST', `/beta/${encodeURIComponent(pid.value)}/members/${m.identity}`, { state, reason: reasons[m.identity] || '' });
    delete reasons[m.identity];
  });

// BP23: a leaked file's mark, read where a build of this beta has a slot in a file of its size.
async function traceFile(ev) {
  const file = ev.target.files?.[0];
  traced.value = null;
  traceNote.value = '';
  if (!file) return;
  const slots = builds.value.flatMap(b => (b.slots || []).filter(s => s.size === file.size));
  if (!slots.length) {
    traceNote.value = 'Not one of this beta\'s marked files: its size matches none.';
    return;
  }
  busy.value = true;
  try {
    let last = null;
    for (const s of slots) {
      const bytes = new Uint8Array(await file.slice(s.offset, s.offset + s.len).arrayBuffer());
      const mark = Array.from(bytes, x => x.toString(16).padStart(2, '0')).join('');
      last = await api('POST', `/beta/${encodeURIComponent(pid.value)}/trace`, { mark });
      if (last.found) break;
    }
    traced.value = last;
  } catch (e) {
    error.value = e.message;
  } finally {
    busy.value = false;
    ev.target.value = '';
  }
}

const pidPath = () => encodeURIComponent(pid.value);
const saveIssue = i =>
  run(async () => {
    await api('POST', `/beta/${pidPath()}/issues`, { id: i.id, build: Number(i.build) || 0, title: i.title, workaround: i.workaround || '', status: i.status || 'open' });
    if (!i.id) Object.assign(newIssue, { title: '', workaround: '' });
  });
const saveItem = c =>
  run(async () => {
    await api('POST', `/beta/${pidPath()}/checklist`, c);
    if (!c.id) newItem.item = '';
  });
const linkIssue = (f, issue) => run(() => api('POST', `/beta/feedback/${f.id}`, { issue }));
const setLead = (m, lead) => run(() => api('POST', `/beta/${pidPath()}/members/${m.identity}/lead`, { lead }));
const handle = (f, state) =>
  run(async () => {
    await api('POST', `/beta/feedback/${f.id}`, { state, answer: state ? '' : answers[f.id] || '' });
    delete answers[f.id];
  });

watch(rfilter, loadLists);
watch(ffilter, loadLists);
watch(() => live.betaTick, () => { loadProgrammes(); loadLists(); });
onMounted(loadProgrammes);
</script>

<style scoped>
.settings { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 10px 14px; align-items: end; }
.settings label { display: flex; flex-direction: column; gap: 4px; font-size: 13px; color: var(--soft); }
.settings .wide { grid-column: 1 / -1; }
.split { grid-template-columns: minmax(300px, 1fr) minmax(0, 1.2fr); align-items: start; }
.cards { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 8px; }
.card { border: 1px solid var(--line); border-radius: 10px; background: var(--panel-2); padding: 10px 12px; display: flex; flex-direction: column; gap: 6px; }
.why { margin: 0; white-space: pre-wrap; word-break: break-word; }
.between { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.tight { gap: 6px; flex-wrap: wrap; }
.grow { flex: 1 1 160px; min-width: 0; }
.nowrap { white-space: nowrap; }
.mono { font-family: var(--mono, monospace); }
.seg .pill { margin-left: 6px; }
@media (max-width: 1100px) { .split { grid-template-columns: 1fr; } }
</style>
