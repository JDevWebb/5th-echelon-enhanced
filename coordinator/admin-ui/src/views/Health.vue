<template>
  <PageTop title="Game health" sub="Is the release holding up? Crashes, joins into matches and fair-play signals, the last 7 days against the 7 before.">
    <template #stats>
      <Stat :value="fmt.n(week.crashes)" label="Crashes, 7 days" :sub="change(week.crashes, before.crashes, 'crashes')" :tone="tone(week.crashes, before.crashes)" />
      <Stat :value="fmt.n(week.crashPlayers)" label="Crashed, players a day" :sub="`at most, 7 days · ${fmt.n(before.crashPlayers)} the week before`" />
      <Stat :value="rate(week)" label="Joins that worked, 7 days" :sub="`${rate(before)} the week before · ${fmt.n(week.failed)} failed`" :tone="rateTone(week)" />
      <Stat :value="h ? fmt.n(h.outdated.not_back) : '–'" label="Outdated, not back" :sub="h ? `of ${fmt.n(h.outdated.refused)} refused in 24 h` : ''" :tone="h?.outdated.not_back ? 'warn' : ''" />
    </template>
    <RouterLink class="btn" to="/crashes">All crashes</RouterLink>
  </PageTop>

  <div v-if="!h" class="panel"><div class="empty">{{ error || 'Loading…' }}</div></div>
  <template v-else>
    <div class="grid cols-2">
      <section class="panel">
        <header><h2>Crashes per day</h2><span class="small muted">from games with diagnostics on, and crash exit codes with no record · UTC days</span></header>
        <DayBars :days="crashDays" field="all" :label="d => `${fmt.n(d.all)} crashes${d.exit_crashes ? ` (${fmt.n(d.exit_crashes)} by exit code only)` : ''}, ${fmt.n(d.crash_players)} players`" />
      </section>
      <section class="panel">
        <header><h2>Joins into matches that worked</h2><span class="small muted">% a day · host migrations left out</span></header>
        <DayBars :days="joinDays" field="rate" :label="d => `${d.rate}% of ${fmt.n(d.joined + d.join_failed)} (${fmt.n(d.join_failed)} failed)`" />
      </section>
    </div>
    <div class="grid cols-2">
      <section class="panel">
        <header><h2>Crash places, 24 hours</h2><RouterLink class="small" to="/crashes">Grouped, with marks →</RouterLink></header>
        <div v-if="h.crash_places.length" class="table-wrap">
          <table>
            <thead><tr><th>Place</th><th class="r">Crashes</th><th class="r">Players</th><th>Who</th></tr></thead>
            <tbody>
              <tr v-for="c in h.crash_places" :key="c.place">
                <td><RouterLink class="mono small" :to="{ path: '/crashes', query: { place: c.place } }">{{ c.place }}</RouterLink></td>
                <td class="r">{{ fmt.n(c.count) }}</td>
                <td class="r">{{ fmt.n(c.players) }}</td>
                <td class="small muted">{{ c.names.join(', ') }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <div v-else class="empty">No crashes in 24 hours.</div>
      </section>
      <section class="panel">
        <header><h2>Fair-play signals, 24 hours</h2><RouterLink class="small" to="/review">Data review →</RouterLink></header>
        <div v-if="h.fair_play.length" class="meters">
          <div v-for="f in h.fair_play" :key="f.check" class="meter">
            <div class="meter-row"><span>{{ CHECK[f.check] || f.check }}</span><span class="mono small muted">{{ fmt.n(f.count) }} · {{ fmt.n(f.players) }} players</span></div>
            <div class="meter-bar"><i :style="{ width: `${(100 * f.count) / maxSignal}%` }"></i></div>
          </div>
          <p class="small muted">Report only. One check firing for many players at once is more often noise than cheating: open a player to see theirs.</p>
        </div>
        <div v-else class="empty">None in 24 hours.</div>
      </section>
    </div>
  </template>
</template>

<script setup>
// Game health (the admin redesign, 0.5.7): /api/home's 14 days, as the last week against the one
// before, and the last day's crash places and fair-play signals. The crashes themselves, grouped
// and marked, stay on the Crashes tab.
import { computed } from 'vue';
import DayBars from '../components/DayBars.vue';
import PageTop from '../components/PageTop.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { useLoad } from '../lib/data.js';
import { fmt } from '../lib/fmt.js';

const CHECK = { weapon: 'Weapon switches', pawn: 'Own character state', code: 'Outside code changes', rules: 'Rules unlike the host\'s', name: 'Shown name', self: 'Add-on changed', witness: 'Witness reports' };
const { data: h, error } = useLoad(() => api('GET', '/home?days=14'));
const sum = list => ({
  crashes: list.reduce((n, d) => n + d.crashes + (d.exit_crashes || 0), 0),
  crashPlayers: Math.max(0, ...list.map(d => d.crash_players)),
  joined: list.reduce((n, d) => n + d.joined, 0),
  failed: list.reduce((n, d) => n + d.join_failed, 0),
});
// A crash record's count and the games that ended with a crash's exit code and left none
// (0.5.9: exit code only), together.
const crashDays = computed(() => (h.value?.days || []).map(d => ({ ...d, all: d.crashes + (d.exit_crashes || 0) })));
const week = computed(() => sum((h.value?.days || []).slice(-7)));
const before = computed(() => sum((h.value?.days || []).slice(0, -7)));
const rate = w => (w.joined + w.failed ? `${fmt.n((100 * w.joined) / (w.joined + w.failed), 1)}%` : '–');
const rateTone = w => {
  if (!(w.joined + w.failed)) return '';
  const r = w.joined / (w.joined + w.failed);
  return r < 0.9 ? 'bad' : r < 0.95 ? 'warn' : 'ok';
};
const change = (now, then, what) => {
  if (!then) return `none the week before`;
  const p = Math.round((100 * (now - then)) / then);
  return `${p > 0 ? '+' : ''}${p}% on the week before (${fmt.n(then)} ${what})`;
};
const tone = (now, then) => (then && now > then * 1.25 ? 'warn' : '');
const joinDays = computed(() => (h.value?.days || []).map(d => ({ ...d, rate: d.joined + d.join_failed ? Math.round((1000 * d.joined) / (d.joined + d.join_failed)) / 10 : 0 })));
const maxSignal = computed(() => Math.max(1, ...(h.value?.fair_play || []).map(f => f.count)));
</script>
