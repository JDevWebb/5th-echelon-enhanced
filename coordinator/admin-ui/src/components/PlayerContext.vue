<template>
  <aside class="panel context" aria-label="What we know about this player">
    <header><span class="label">What we know</span></header>
    <div v-if="state === 'looking'" class="empty">Looking them up…</div>
    <div v-else-if="state === 'none'" class="empty">No account found for {{ name || 'them' }}.</div>
    <template v-else-if="p">
      <div class="context-who">
        <RouterLink :to="playerLink"><b>{{ p.name }}</b></RouterLink>
        <span class="small" :class="p.online ? 'ok-text' : 'muted'">{{ p.online ? 'Online now' : p.last_seen ? `Seen ${fmt.ago(p.last_seen)}` : 'Never seen' }}</span>
      </div>
      <dl class="context-facts">
        <template v-for="f in facts" :key="f[0]">
          <dt>{{ f[0] }}</dt>
          <dd :class="f[2] || ''">{{ f[1] }}</dd>
        </template>
      </dl>
      <RouterLink class="small" :to="playerLink">Their page and timeline →</RouterLink>
    </template>
  </aside>
</template>

<script setup>
// Triage's side panel (the admin redesign): the player behind a support conversation, a report or
// a reported message, as their page and their last 7 days' events tell it. Found by identity
// where there is one, else by name on the item's server.
import { computed, ref, watch } from 'vue';
import { api } from '../lib/api.js';
import { fmt, serverName } from '../lib/fmt.js';
import { live } from '../lib/live.js';

const props = defineProps({ identity: String, name: String, server: String });
const state = ref('looking');
const p = ref(null);
const detail = ref(null);
const events = ref([]);

watch(() => [props.identity, props.name, props.server], async () => {
  state.value = 'looking';
  p.value = null;
  detail.value = null;
  events.value = [];
  try {
    const q = props.identity || props.name;
    if (!q) { state.value = 'none'; return; }
    const found = (await api('GET', `/search?q=${encodeURIComponent(q)}`)).players || [];
    const lower = (props.name || '').toLowerCase();
    const hit = (props.identity && found.find(x => x.identity === props.identity))
      || found.find(x => x.name.toLowerCase() === lower && (!props.server || x.servers.includes(props.server)))
      || found.find(x => x.name.toLowerCase() === lower);
    if (!hit) { state.value = 'none'; return; }
    p.value = hit;
    state.value = 'found';
    const [d, t] = await Promise.all([
      api('GET', `/players/${encodeURIComponent(hit.server)}/${hit.id}`),
      api('GET', `/players/${encodeURIComponent(hit.server)}/${hit.id}/timeline?days=7`),
    ]);
    detail.value = d;
    events.value = t.events || [];
  } catch {
    if (!p.value) state.value = 'none';
  }
}, { immediate: true });

const playerLink = computed(() => (p.value ? `/players/${encodeURIComponent(p.value.server)}/${p.value.id}` : '/players'));
const relays = computed(() => new Map((live.overview?.servers || []).map(sv => [sv.id, serverName(sv)])));
const count = kind => events.value.filter(e => e.kind === kind).reduce((n, e) => n + (e.count || 1), 0);
const facts = computed(() => {
  const x = p.value;
  const d = detail.value;
  const out = [];
  out.push(['Play time this week', `${fmt.n((x.week_seconds || 0) / 3600, 1)} h · ${fmt.n(x.sessions)} sessions in all`]);
  if (x.accounts > 1) out.push(['Accounts', `${x.accounts}, on ${x.servers.length} server${x.servers.length > 1 ? 's' : ''}`]);
  if (!d) return out;
  const nat = events.value.find(e => e.kind === 'nat');
  if (nat) out.push(['Connection', nat.detail?.relayed ? `Relayed through ${relays.value.get(nat.detail.relay) || nat.detail.relay || 'the relay'}` : 'Direct']);
  const signin = events.value.find(e => e.kind === 'signin' && e.detail?.graphics);
  if (signin) out.push(['Renderer', `DirectX ${signin.detail.graphics === 'dx9' ? 9 : 11}`]);
  const trouble = [
    [count('crash'), 'crash', 'crashes'], [count('relay_drop'), 'relay drop', 'relay drops'],
    [events.value.filter(e => e.kind === 'join_failed' && e.detail?.outcome !== 'full').length, 'failed join', 'failed joins'],
    [count('signin_refused'), 'refused sign-in', 'refused sign-ins'],
  ].filter(([n]) => n).map(([n, one, many]) => `${n} ${n === 1 ? one : many}`);
  out.push(['Last 7 days', trouble.length ? trouble.join(' · ') : 'Nothing went wrong', trouble.length ? 'warn-text' : '']);
  const fair = (d.fair_play || []).filter(r => !r.noise).length;
  out.push(['Fair play', fair ? `${fair} kind${fair > 1 ? 's' : ''} of note, 14 days` : 'Nothing noted', fair ? 'warn-text' : '']);
  if (d.network_ban || x.banned_accounts) out.push(['Banned', d.network_ban ? `across the network${d.network_ban.reason ? `: ${d.network_ban.reason}` : ''}` : `${x.banned_accounts} account${x.banned_accounts > 1 ? 's' : ''}`, 'bad-text']);
  if ((d.mutes || []).length) out.push(['Muted', `in ${d.mutes.map(m => m.room).join(', ')}`, 'warn-text']);
  out.push(['Reports they sent', `${(d.reports_sent || []).length}${(d.reports_sent || []).some(r => r.status === 'open') ? `, ${(d.reports_sent || []).filter(r => r.status === 'open').length} open` : ''}`]);
  return out;
});
</script>
