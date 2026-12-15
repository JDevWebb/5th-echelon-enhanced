<template>
  <section class="panel">
    <header>
      <h2>Timeline</h2>
      <span class="small muted">their own events, in words · times in your time zone</span>
      <div class="seg" role="group" aria-label="Days">
        <button v-for="d in [3, 7, 14]" :key="d" type="button" :aria-pressed="String(days === d)" @click="days = d">{{ d }} days</button>
      </div>
    </header>
    <div v-if="!data" class="empty">{{ error || 'Loading…' }}</div>
    <div v-else-if="!sessions.length" class="empty">Nothing in {{ days }} days.</div>
    <div v-else class="tl">
      <nav class="tl-sessions" aria-label="Sessions">
        <button
          v-for="(s, i) in sessions" :key="s.start" type="button" class="tl-session" :aria-pressed="String(i === picked)"
          @click="picked = i"
        >
          <b>{{ dayTime(s.start) }}</b>
          <span class="small muted">{{ span(s) }} · {{ s.items.length }} events</span>
          <span v-if="s.bad || s.warn" class="small" :class="s.bad ? 'bad-text' : 'warn-text'">{{ [s.bad && `${s.bad} problem${s.bad > 1 ? 's' : ''}`, s.warn && `${s.warn} warning${s.warn > 1 ? 's' : ''}`].filter(Boolean).join(' · ') }}</span>
        </button>
        <p v-if="data.more" class="small muted">Only the latest {{ data.events.length }} events.</p>
      </nav>
      <ol class="tl-events">
        <li v-for="(e, i) in current.items" :key="i" :class="e.tone">
          <span class="tl-time mono small">{{ clock(e.at) }}</span>
          <span class="tl-dot" aria-hidden="true"></span>
          <span class="tl-what">
            <b>{{ e.title }}<span v-if="e.count > 1" class="muted"> ×{{ e.count }}</span></b>
            <span v-if="e.detail" class="small muted">{{ e.detail }}</span>
            <RouterLink v-if="e.link" class="small" :to="e.link.to">{{ e.link.text }}</RouterLink>
          </span>
        </li>
      </ol>
    </div>
  </section>
</template>

<script setup>
// A player's own events in words, a session at a time (the admin redesign: their page tells what
// happened without the Sessions page's chart): /api/players/<server>/<id>/timeline. A sign-in, or
// two hours without an event, starts a session.
import { computed, ref, watch } from 'vue';
import { api } from '../lib/api.js';
import { useLoad } from '../lib/data.js';
import { serverName } from '../lib/fmt.js';
import { live } from '../lib/live.js';

const props = defineProps({ server: String, id: [Number, String], name: String });
const days = ref(3);
const { data, error } = useLoad(() => api('GET', `/players/${encodeURIComponent(props.server)}/${props.id}/timeline?days=${days.value}`), () => [props.server, props.id, days.value]);
const picked = ref(0);
watch(data, () => { picked.value = 0; });

const GAP = 2 * 3600;
const REFUSED = { outdated: 'an outdated launcher or game', maintenance: 'a maintenance window', no_current_client: 'the game started without the launcher', wrong_password: 'a wrong password', too_many: 'too many failed sign-ins', beta: 'a beta\'s server (not a tester)', beta_files: 'game files not the originals (a beta\'s server)', name_not_allowed: 'a name that breaks the rules' };
const VIA = { invite: 'by invitation', party: 'with their party', search: 'from a search', 'join-now': 'with Join now', migration: 'when the host changed' };
const LEAVE = { left: 'left', abandoned: 'abandoned it', removed: 'was removed', dropped: 'dropped', closed: 'closed the game', split: 'moved on' };
const STATES = { RoundState_Started: ['Round started', 'ok'], RoundState_Ended: ['Round ended', ''], RoundState_PostMatch: ['Match over', ''] };
const relays = computed(() => new Map((live.overview?.servers || []).map(sv => [sv.id, serverName(sv)])));
const relay = id => (id ? relays.value.get(id) || id : '');
const kindName = k => ({ svm: 'Spies vs Mercs', coop: 'co-op' }[k] || k || '');
const room = d => `${d.room_kind === 'party' ? 'party' : d.room_kind === 'match' ? `${kindName(d.mode)} match`.trim() : 'room'}`;
const whose = (d, me) => (d.host_name && d.host_name !== me ? `${d.host_name}'s ${room(d)}` : `their own ${room(d)}`);
const ms = v => (v != null ? `${Math.round(v)} ms` : '');

/** One event in words: { title, detail, tone, link }, or null to leave it out. */
function say(e, me) {
  const d = e.detail || {};
  switch (e.kind) {
    case 'signin': return { title: 'Signed in', detail: d.graphics ? `DirectX ${d.graphics === 'dx9' ? 9 : 11}` : '', tone: 'ok' };
    case 'signout': return { title: d.how === 'timed_out' ? 'Signed out: timed out' : 'Signed out', detail: d.how === 'closed' ? 'closed the game' : '', tone: d.how === 'timed_out' ? 'warn' : '' };
    case 'signin_refused': return { title: 'Sign-in refused', detail: `${REFUSED[d.reason] || d.reason || ''}${d.via ? ` · ${d.via === 'api' ? 'launcher or add-on' : 'the game'}` : ''}`, tone: 'warn' };
    case 'nat': return { title: d.relayed ? `Relayed through ${relay(d.relay) || 'the relay'}` : 'Direct connection', detail: d.why ? `why: ${String(d.why).replace(/_/g, ' ')}` : '', tone: '' };
    case 'room': return { title: `Made ${d.private ? 'a private ' : 'a '}${room(d)}`, detail: '', tone: '' };
    case 'search': return { title: 'Searched for a match', detail: `${d.found ?? 0} found${d.steered ? ` · steered ${d.steered}` : ''}`, tone: '' };
    case 'join': return {
      title: `Joined ${whose(d, me)}`, tone: d.via === 'migration' ? '' : 'ok',
      detail: [VIA[d.via] || d.via, d.relayed ? 'relayed' : d.relayed === false ? 'direct' : '', d.host_ping_ms != null ? `host ${ms(d.host_ping_ms)}` : '', d.relay_ms != null ? `through the relay ${ms(d.relay_ms)}` : ''].filter(Boolean).join(' · '),
    };
    case 'join_failed': return { title: `Couldn't join ${whose(d, me)}`, detail: [d.outcome, d.code].filter(Boolean).join(' · '), tone: d.outcome === 'full' ? 'warn' : 'bad' };
    case 'leave': return { title: d.host_name === me ? `Their ${room(d)} ${d.ended ? 'closed' : 'went on without them'}` : `Left ${whose(d, me)}`, detail: LEAVE[d.how] || d.how || '', tone: d.how === 'dropped' ? 'warn' : '' };
    case 'match_state': {
      const s = STATES[d.state];
      return s ? { title: s[0], detail: '', tone: s[1] } : null;
    }
    case 'round_result': return { title: `Round ${d.round ?? ''} result`.replace('  ', ' '), detail: [d.winner_player ? `${d.winner_player} won` : d.winner_team != null ? `team ${d.winner_team} won` : '', d.score ? `score ${typeof d.score === 'object' ? JSON.stringify(d.score) : d.score}` : ''].filter(Boolean).join(' · '), tone: '' };
    case 'crash': if (d.kind === 'silent_end') return { title: d.code ? 'Game ended silently' : 'Game ended silently (its log just stopped)', detail: [d.place, d.code, d.doing].filter(Boolean).join(' · '), tone: 'warn' };
      return { title: d.kind === 'freeze' ? 'Game froze' : 'Game crashed', detail: [d.place, d.doing].filter(Boolean).join(' · '), tone: 'bad', link: d.place ? { to: { path: '/crashes', query: { place: d.place } }, text: 'Open the crash →' } : null };
    case 'relay_drop': return { title: 'The relay lost their traffic', detail: [d.direction, d.player_quiet ? 'their own connection stalled' : ''].filter(Boolean).join(' · '), tone: 'warn' };
    case 'tunnel': return { title: d.open ? 'Came through the tunnel' : 'Tunnel closed', detail: d.at ? relay(d.at) : '', tone: '' };
    case 'address_change': return { title: 'Their address changed', detail: [d.net, d.outcome].filter(Boolean).join(' · '), tone: 'warn' };
    case 'unreachable': return { title: `Couldn't reach ${d.peer || 'another player'}`, detail: d.relayed ? 'relayed' : '', tone: 'warn' };
    case 'nat_missing': return { title: 'Online without a connection check', detail: d.after_secs ? `after ${d.after_secs} s` : '', tone: 'warn' };
    case 'login_stalled': return { title: 'Sign-in stalled', detail: 'the game never answered the server', tone: 'warn' };
    case 'oversized': return { title: 'In a match over its size', detail: `${d.players} players in a ${d.size}-player mode`, tone: 'warn' };
    case 'unjoinable': return d.hidden
      ? { title: 'Their match let nobody in', detail: `room ${d.room} · ${d.failures} failed joins from ${d.networks} networks over ${d.secs} s · out of searches for ${Math.round((d.for ?? 600) / 60)} min`, tone: 'warn' }
      : { title: 'Their match is back in searches', detail: [`room ${d.room}`, d.why].filter(Boolean).join(' · '), tone: '' };
    case 'invite': return { title: `Invited ${d.to || 'someone'}`, detail: '', tone: '' };
    case 'invite_delivered': return { title: `${d.requested ? 'Asked to join' : 'Got an invite from'} ${d.from || 'someone'}`, detail: '', tone: '' };
    case 'join-request': return { title: `Asked to join ${d.host || 'a host'}`, detail: d.via || '', tone: '' };
    case 'queue': return { title: 'Waiting for a full match', detail: [d.place != null ? `place ${d.place}` : '', d.told, d.refused, d.left ? 'left the line' : ''].filter(Boolean).join(' · '), tone: '' };
    // e.noise: not evidence (0.5.8's weapon and health checks), so not a warning.
    case 'fair_play': return { title: `Fair play: ${d.check || 'a check'}${e.noise ? ' (not counted)' : ''}`, detail: d.detail || '', tone: e.noise || d.check === 'mods' ? '' : 'warn' };
    case 'player_report': return { title: 'Reported a player', detail: d.reported ? `${d.reported}${d.reason ? `: ${d.reason}` : ''}` : '', tone: 'warn' };
    case 'log_sent': return { title: 'Sent their game\'s log', detail: '', tone: '', link: d.report ? { to: `/reports/${d.report}`, text: 'Open the report →' } : null };
    case 'recording': return {
      title: 'Match recorded', detail: [d.map, d.seconds ? `${Math.round(d.seconds / 60)} min` : '', d.kills != null ? `${d.kills} kills` : ''].filter(Boolean).join(' · '), tone: '',
      link: d.id ? { to: `/replay/${encodeURIComponent(props.server)}/${props.id}/${d.id}`, text: 'Watch the replay →' } : null,
    };
    case 'report_refused': return { title: 'Their report wasn\'t taken', detail: d.why || '', tone: 'warn' };
    default: return { title: e.kind.replace(/[_-]/g, ' '), detail: '', tone: '' };
  }
}

const sessions = computed(() => {
  const events = [...(data.value?.events || [])].reverse();
  const out = [];
  let cur = null;
  let last = 0;
  for (const e of events) {
    if (!cur || e.kind === 'signin' || e.at - last > GAP) {
      cur = { start: e.at, end: e.at, items: [], bad: 0, warn: 0 };
      out.push(cur);
    }
    last = Math.max(e.at, e.last_at || e.at);
    cur.end = last;
    const s = say(e, props.name);
    if (!s) continue;
    cur.items.push({ ...s, at: e.at, count: e.count });
    if (s.tone === 'bad') cur.bad += 1;
    if (s.tone === 'warn') cur.warn += 1;
  }
  return out.filter(s => s.items.length).reverse();
});
const current = computed(() => sessions.value[Math.min(picked.value, sessions.value.length - 1)] || { items: [] });
const dayTime = t => new Date(t * 1000).toLocaleString(undefined, { weekday: 'short', day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
const clock = t => new Date(t * 1000).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
const span = s => {
  const m = Math.round((s.end - s.start) / 60);
  return m < 60 ? `${m} min` : `${Math.floor(m / 60)} h ${m % 60} min`;
};
</script>
