<template>
  <PageTop title="Servers" sub="Every member of the network, as each last reported.">
    <template v-if="o" #stats>
      <Stat :value="fmt.n(online)" :unit="`/ ${o.servers.length}`" label="Online" :tone="online < o.servers.length ? 'warn' : ''" />
      <Stat :value="fmt.n(players)" label="Players online" />
      <Stat :value="fmt.n(relayed)" label="Relayed now" :sub="players ? `${Math.round(100 * relayed / Math.max(players, 1))}% of players` : ''" />
      <Stat :value="fmt.n(delisted)" label="Delisted" :tone="delisted ? 'warn' : ''" />
      <Stat :value="o.rollout.target || '–'" label="Release" :sub="behind ? `${behind} behind` : 'all on it'" />
    </template>
    <RouterLink class="btn" to="/updates">Releases</RouterLink>
  </PageTop>
  <template v-if="o">
    <div v-if="o.servers.length" class="servers">
      <section v-for="sv in ordered" :key="sv.id" class="panel server">
        <header>
          <div>
            <h2><span class="dot" :class="serverStatus(sv)[0]" :title="serverStatus(sv)[1]"></span><RouterLink :to="`/servers/${encodeURIComponent(sv.id)}`">{{ serverName(sv) }}</RouterLink></h2>
            <p class="meta">{{ [sv.listing?.region, sv.listing?.host].filter(Boolean).join(' · ') }}</p>
          </div>
          <span class="pills">
            <span class="pill role" :class="role(sv).cls" :title="role(sv).title">{{ role(sv).label }}</span>
            <span class="pill" :class="updatePill(sv, o.rollout)[0]">{{ updatePill(sv, o.rollout)[1] }}</span>
          </span>
        </header>
        <p v-if="sv.delisted" class="callout warn">Delisted: {{ sv.delisted }}</p>
        <p v-if="!sv.online" class="callout bad">Offline since {{ fmt.when(sv.last_seen) }}</p>
        <p v-for="clash in sv.name_clashes || []" :key="clash" class="callout warn">Name: {{ clash }}</p>
        <p v-if="sv.host_check && !sv.host_check.ok" class="callout warn">Not in the directory: the server at its host didn't answer as this one ({{ sv.host_check.why }})</p>
        <div class="bars">
          <Bar label="CPU" :frac="(sys(sv).cpu_percent || 0) / 100" :text="fmt.pct(sys(sv).cpu_percent)" />
          <Bar label="Memory" :frac="sys(sv).mem_total ? (sys(sv).mem_total - sys(sv).mem_available) / sys(sv).mem_total : 0" :text="sys(sv).mem_total ? fmt.bytes(sys(sv).mem_total - sys(sv).mem_available) : '–'" />
          <Bar label="Disk" :frac="sys(sv).disk_total ? 1 - sys(sv).disk_free / sys(sv).disk_total : 0" :text="sys(sv).disk_total ? `${fmt.bytes(sys(sv).disk_free)} free` : '–'" />
        </div>
        <div class="facts">
          <div v-if="role(sv).key !== 'relay'" class="fact"><b>{{ fmt.n(sv.metrics?.players?.online) }}</b><span>players online</span></div>
          <div class="fact"><b>{{ fmt.n(sv.listing?.relayed || 0) }}</b><span>relayed now</span></div>
          <div class="fact"><b>{{ fmt.rate(last(sv.id).rx) }}</b><span>in</span></div>
          <div class="fact"><b>{{ fmt.rate(last(sv.id).tx) }}</b><span>out</span></div>
          <div class="fact"><b>{{ fmt.ms(sv.ping_ms) }}</b><span>ping from coordinator</span></div>
          <div class="fact"><b>{{ fmt.dur(sv.metrics?.uptime_secs) }}</b><span>server uptime</span></div>
          <div class="fact"><b>{{ sys(sv).load ? sys(sv).load[0].toFixed(2) : '–' }}</b><span>load · {{ sys(sv).cpus || '?' }} CPUs</span></div>
        </div>
      </section>
    </div>
    <div v-else class="panel empty">No servers have joined yet. Install one with install-server.sh and the join token.</div>
    <section v-if="linkRows.rows.length" class="panel">
      <header><h2>Between the servers</h2><span class="small muted">Round trip on the link from each server (row) to each other (column): the median of its last 10 minutes</span></header>
      <div class="table-wrap">
        <table>
          <thead><tr><th>From \ to</th><th v-for="id in linkRows.to" :key="id" class="r">{{ nameOf(id) }}</th></tr></thead>
          <tbody>
            <tr v-for="row in linkRows.rows" :key="row.sv.id">
              <td>{{ serverName(row.sv) }}</td>
              <td v-for="cell in row.cells" :key="cell.id" class="r" :title="linkTitle(cell.link)">{{ cell.id === row.sv.id ? '·' : fmt.ms(cell.link?.ms) }}<span v-if="cell.link?.lost" class="muted small"> ({{ cell.link.lost }} lost)</span></td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
    <section v-if="checks.length" class="panel">
      <header><h2>Player addresses: relay against matchmaking</h2><span class="small muted">Where a relay saw each player, against where they signed in to the matchmaking server, since it started {{ fmt.dur(mm?.metrics?.uptime_secs) }} ago</span></header>
      <div class="table-wrap">
        <table>
          <thead><tr><th>Relay</th><th class="r">Checks</th><th class="r">Same address</th><th class="r">Same /24 (taken)</th><th class="r">Further (not taken)</th></tr></thead>
          <tbody>
            <tr v-for="c in checks" :key="c.relay">
              <td>{{ nameOf(c.relay) }}</td>
              <td class="r">{{ fmt.n(c.checks) }}</td>
              <td class="r">{{ fmt.n(c.same) }}</td>
              <td class="r">{{ fmt.n(c.near) }} <span class="muted small">{{ share(c.near, c.checks) }}</span></td>
              <td class="r">{{ fmt.n(c.far) }} <span class="muted small">{{ share(c.far, c.checks) }}</span></td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </template>
  <div v-else class="empty">Loading…</div>
</template>

<script setup>
import { computed, onMounted } from 'vue';
import PageTop from '../components/PageTop.vue';
import Bar from '../components/Bar.vue';
import Stat from '../components/Stat.vue';
import { api } from '../lib/api.js';
import { ensureOverview, useLoad } from '../lib/data.js';
import { fmt, serverName, serverStatus, updatePill } from '../lib/fmt.js';
import { live } from '../lib/live.js';

onMounted(() => ensureOverview().catch(() => {}));
const o = computed(() => live.overview);
const online = computed(() => o.value.servers.filter(sv => sv.online).length);
const players = computed(() => o.value.servers.reduce((n, sv) => n + (sv.online ? sv.metrics?.players?.online || 0 : 0), 0));
const delisted = computed(() => o.value.servers.filter(sv => sv.delisted).length);
const behind = computed(() => o.value.servers.filter(sv => o.value.rollout.target && sv.listing?.version && sv.listing.version !== o.value.rollout.target).length);
const sys = sv => sv.metrics?.system || {};
// Each server's part in the network (0.5.2's A1): the matchmaking server players sign in to, the
// relays near them, or a game server of its own on a network without relays.
const hasRelays = computed(() => o.value.servers.some(sv => sv.listing?.role === 'relay'));
function role(sv) {
  if (sv.listing?.role === 'relay') return { key: 'relay', label: 'Relay', cls: 'info', title: 'Relays players near it; nobody signs in here' };
  if (hasRelays.value) return { key: 'mm', label: 'Matchmaking', cls: 'ok', title: 'Everyone signs in and finds matches here; it relays players near it too' };
  return { key: 'game', label: 'Game server', cls: '', title: 'Players sign in and play here' };
}
const relayed = computed(() => o.value.servers.reduce((n, sv) => n + (sv.online ? sv.listing?.relayed || 0 : 0), 0));
// Matchmaking first, then the relays by players relayed, then the rest.
const ordered = computed(() => {
  const rank = sv => ({ mm: 0, game: 1, relay: 2 })[role(sv).key];
  return [...o.value.servers].sort((a, b) => rank(a) - rank(b) || (b.listing?.relayed || 0) - (a.listing?.relayed || 0) || serverName(a).localeCompare(serverName(b)));
});
// The links between the network's servers (0.5.9): each relay and the matchmaking server time
// their links to the others and report the median with their metrics (link_rtt).
const nameOf = id => { const sv = o.value.servers.find(s => s.id === id); return sv ? serverName(sv) : id; };
const linkTo = (sv, id) => (sv.metrics?.link_rtt || []).find(l => l.to === id);
const linkTitle = l => (l ? `quickest ${fmt.ms(l.min_ms)} · ${l.answered} answered, ${l.lost} lost in 10 minutes` : '');
const linkRows = computed(() => {
  const from = ordered.value.filter(sv => sv.online && sv.metrics?.link_rtt?.length);
  const ids = new Set(from.map(sv => sv.id));
  for (const sv of from) for (const l of sv.metrics.link_rtt) ids.add(l.to);
  const rank = new Map(ordered.value.map((sv, i) => [sv.id, i]));
  const to = [...ids].sort((a, b) => (rank.get(a) ?? Infinity) - (rank.get(b) ?? Infinity) || a.localeCompare(b));
  return { to, rows: from.map(sv => ({ sv, cells: to.map(id => ({ id, link: linkTo(sv, id) })) })) };
});
// The matchmaking server's checks of where a relay saw a player against where they signed in.
const mm = computed(() => o.value.servers.find(sv => sv.online && sv.metrics?.relay_address_checks?.length));
const checks = computed(() => mm.value?.metrics?.relay_address_checks || []);
const share = (n, all) => all ? `${Math.round(100 * n / all)}%` : '';
const { data: hour } = useLoad(() => api('GET', '/series?range=3600'));
const last = id => (hour.value?.points?.[id] || []).at(-1) || {};
</script>

<style scoped>
.pills { display: flex; gap: 6px; align-items: center; }
</style>
