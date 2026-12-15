<template>
  <PageTop title="Home" sub="The network at a glance: today so far against yesterday, what's waiting on you, the servers and the releases.">
    <template #stats>
      <Stat :value="fmt.n(playing)" label="Online now" :sub="`${fmt.n(Math.max(o.peak_24h || 0, playing))} at most in 24 h`" />
      <RouterLink class="tile-link" to="/players"><Stat :value="today ? fmt.n(today.players) : '–'" label="Players today" :sub="versus('players')" /></RouterLink>
      <Stat :value="today ? hours(today.minutes) : '–'" label="Play time today" :sub="yesterday ? `${hours(yesterday.minutes)} yesterday` : ''" />
      <Stat :value="today ? fmt.n(today.new_players) : '–'" label="New players" :sub="versus('new_players')" />
      <RouterLink class="tile-link" to="/health"><Stat :value="joinRate(today)" label="Joins that worked" :sub="yesterday ? `${joinRate(yesterday)} yesterday` : ''" :tone="joinTone" /></RouterLink>
      <RouterLink class="tile-link" to="/crashes"><Stat :value="fmt.n(crashCount(today))" label="Crashes today" :sub="today ? `${fmt.n(today.crash_players)} players · ${fmt.n(crashCount(yesterday))} yesterday` : ''" /></RouterLink>
      <RouterLink class="tile-link" to="/inbox"><Stat :value="fmt.n(waiting)" label="Waiting on you" :tone="waiting ? 'warn' : ''" :sub="waitingLine" /></RouterLink>
    </template>
    <span class="pill" :class="health.tone"><i class="dot" :class="health.tone"></i> {{ health.text }}</span>
  </PageTop>

  <section v-if="(o.alerts || []).length" class="panel">
    <header><h2>Alerts</h2><RouterLink class="small" to="/alerts">Alerts and their settings →</RouterLink></header>
    <ul class="alerts">
      <li v-for="a in o.alerts" :key="a.id" :class="a.level">
        <span class="pill" :class="a.level">{{ a.level === 'bad' ? 'Down' : 'Warning' }}</span>
        <span class="grow">{{ alertText(a.detail) }}</span>
        <span class="small muted nowrap">since {{ fmt.ago(a.started_at) }}</span>
      </li>
    </ul>
  </section>

  <div class="grid cols-2 home-top">
    <section class="panel">
      <header>
        <h2>Players per day</h2>
        <div class="seg" role="group" aria-label="Days shown">
          <button v-for="d in [10, 30]" :key="d" type="button" :aria-pressed="String(days === d)" @click="days = d">{{ d }} days</button>
        </div>
      </header>
      <DayBars v-if="h" :days="h.days" field="players" :label="d => `${fmt.n(d.players)} players, ${fmt.n(d.new_players)} new`" />
      <div v-else class="empty">{{ error || 'Loading…' }}</div>
      <p v-if="h" class="small muted">Peak {{ fmt.n(peak.players) }} on {{ dayName(peak.day) }} · {{ fmt.n(newTotal) }} new players in {{ h.days.length }} days · today is so far (UTC)</p>
    </section>
    <section class="panel">
      <header><h2>Needs attention</h2><RouterLink class="small" to="/inbox">Triage{{ waiting ? ` (${waiting})` : '' }} →</RouterLink></header>
      <p class="small muted">Longest waiting first: support, reports, reported chat, crashes and alerts</p>
      <ul v-if="attention.length" class="attention">
        <li v-for="i in attention" :key="`${i.kind}:${i.key}`">
          <RouterLink :to="{ path: '/inbox', query: { open: `${i.kind}:${i.key}` } }">
            <span class="kind-chip" :class="i.kind">{{ KIND[i.kind] }}</span>
            <span class="grow attention-text"><b>{{ i.who }}</b><span class="small muted">{{ i.title || '' }}</span></span>
            <span class="mono small nowrap" :class="old(i.at) ? 'warn-text' : 'muted'">{{ fmt.ago(i.at) }}</span>
          </RouterLink>
        </li>
      </ul>
      <div v-else class="empty">{{ inbox ? 'Nothing waiting on you.' : 'Loading…' }}</div>
    </section>
  </div>

  <section class="panel">
    <header><h2>Servers</h2><span class="small muted">Release {{ o.rollout?.target || '–' }} · {{ stage }}</span><RouterLink class="small" to="/servers">Network →</RouterLink></header>
    <ServerTable v-if="o.servers" :overview="o" />
    <div v-else class="empty">Loading…</div>
  </section>

  <div class="grid cols-3">
    <section class="panel">
      <header><h2>Fair-play signals</h2><span class="small muted">last 24 h · report only</span></header>
      <div v-if="h && h.fair_play.length" class="meters">
        <div v-for="f in h.fair_play" :key="f.check" class="meter">
          <div class="meter-row"><span>{{ CHECK[f.check] || f.check }}</span><span class="mono small muted">{{ fmt.n(f.count) }} · {{ fmt.n(f.players) }} players</span></div>
          <div class="meter-bar"><i :style="{ width: `${(100 * f.count) / maxSignal}%` }"></i></div>
        </div>
      </div>
      <div v-else class="empty">{{ h ? 'None in 24 hours.' : 'Loading…' }}</div>
    </section>
    <section class="panel">
      <header><h2>Crashes</h2><RouterLink class="small" to="/crashes">All crashes →</RouterLink></header>
      <ul v-if="h && h.crash_places.length" class="plain-list">
        <li v-for="c in h.crash_places" :key="c.place">
          <RouterLink :to="{ path: '/crashes', query: { place: c.place } }" class="row-link">
            <span class="grow attention-text"><span class="mono small">{{ c.place }}</span><span class="small muted">{{ c.names.join(', ') }}{{ c.players > c.names.length ? ` and ${c.players - c.names.length} more` : '' }}</span></span>
            <span class="mono small">{{ fmt.n(c.count) }}×</span>
          </RouterLink>
        </li>
      </ul>
      <div v-else class="empty">{{ h ? 'No crashes in 24 hours.' : 'Loading…' }}</div>
    </section>
    <section class="panel">
      <header><h2>Releases</h2><RouterLink class="small" to="/updates">Releases and beta →</RouterLink></header>
      <div class="release">
        <span class="label">{{ o.rollout?.stage === 'done' ? 'Live' : 'Rolling out' }}</span>
        <b>{{ o.rollout?.target || 'No release yet' }}</b>
        <span class="small muted">{{ onRelease }} of {{ servers.length }} servers · {{ stage }}</span>
      </div>
      <div v-if="h" class="release">
        <span class="label">Outdated clients, 24 h</span>
        <b>{{ fmt.n(h.outdated.refused) }} refused</b>
        <span class="small muted">{{ fmt.n(h.outdated.not_back) }} not signed in since</span>
      </div>
    </section>
  </div>
</template>

<script setup>
// Home (the admin redesign, 0.5.7): the live numbers from the shell's connection, the days from
// /api/home, and the longest-waiting items from /api/inbox, each linking to where it's dealt with.
import { computed, onMounted, ref } from 'vue';
import DayBars from '../components/DayBars.vue';
import PageTop from '../components/PageTop.vue';
import ServerTable from '../components/ServerTable.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { ensureOverview, useLoad } from '../lib/data.js';
import { alertText, fmt } from '../lib/fmt.js';
import { live } from '../lib/live.js';

const KIND = { support: 'Support', report: 'Report', chat: 'Chat', crash: 'Crash', alert: 'Alert' };
const CHECK = { weapon: 'Weapon switches', pawn: 'Own character state', code: 'Outside code changes', rules: 'Rules unlike the host\'s', name: 'Shown name', self: 'Add-on changed', witness: 'Witness reports' };

onMounted(() => ensureOverview().catch(() => {}));
const o = computed(() => live.overview || {});
const servers = computed(() => o.value.servers || []);
const up = computed(() => servers.value.filter(sv => sv.online));
const playing = computed(() => up.value.reduce((n, sv) => n + (sv.metrics?.players?.online || 0), 0));
const onRelease = computed(() => servers.value.filter(sv => o.value.rollout?.target && sv.listing?.version === o.value.rollout.target).length);
const waiting = computed(() => (o.value.support_open || 0) + (o.value.open_reports || 0) + (o.value.chat_reports || 0) + (o.value.alerts || []).length);
// What's waiting, by kind: the kinds with any.
const waitingLine = computed(() => {
  const parts = [[o.value.support_open, 'support'], [o.value.open_reports, 'reports'], [o.value.chat_reports, 'chat'], [(o.value.alerts || []).length, 'alerts']]
    .filter(([n]) => n)
    .map(([n, what]) => `${fmt.n(n)} ${what}`);
  return parts.join(' · ') || 'nothing waiting';
});
const health = computed(() => {
  const down = servers.value.length - up.value.length;
  if (!servers.value.length) return { tone: '', text: 'No servers yet' };
  if (down) return { tone: 'bad', text: `${down} of ${servers.value.length} servers down` };
  return { tone: 'ok', text: `All ${servers.value.length} servers up` };
});
const stage = computed(() => {
  const r = o.value.rollout || {};
  return r.target ? `${r.paused ? 'paused' : r.stage}` : 'no release yet';
});

const days = ref(10);
const { data: h, error } = useLoad(() => api('GET', `/home?days=${days.value}`), () => days.value);
const today = computed(() => h.value?.days.at(-1));
const yesterday = computed(() => h.value?.days.at(-2));
const peak = computed(() => (h.value?.days || []).reduce((a, d) => (d.players > (a?.players ?? -1) ? d : a), null) || { players: 0, day: 0 });
const newTotal = computed(() => (h.value?.days || []).reduce((n, d) => n + d.new_players, 0));
const maxSignal = computed(() => Math.max(1, ...(h.value?.fair_play || []).map(f => f.count)));
const versus = key => (yesterday.value ? `${fmt.n(yesterday.value[key])} yesterday` : '');
const hours = minutes => `${fmt.n(minutes / 60)} h`;
const crashCount = d => (d ? (d.crashes || 0) + (d.exit_crashes || 0) : null);
const joinRate = d => (d && d.joined + d.join_failed ? `${fmt.n((100 * d.joined) / (d.joined + d.join_failed), 1)}%` : '–');
const joinTone = computed(() => {
  const d = today.value;
  if (!d || !(d.joined + d.join_failed)) return '';
  const r = d.joined / (d.joined + d.join_failed);
  return r < 0.9 ? 'bad' : r < 0.95 ? 'warn' : 'ok';
});
const dayName = t => (t ? new Date(t * 1000).toLocaleDateString(undefined, { weekday: 'short', day: 'numeric', month: 'short', timeZone: 'UTC' }) : '');

const { data: inbox } = useLoad(() => api('GET', '/inbox'));
const attention = computed(() => [...(inbox.value?.items || [])].sort((a, b) => (a.at || 0) - (b.at || 0)).slice(0, 7));
const old = at => at && Date.now() / 1000 - at > 3 * 86_400;
</script>
