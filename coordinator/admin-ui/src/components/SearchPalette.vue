<template>
  <div class="palette-back" @mousedown.self="emit('close')">
    <div class="palette" role="dialog" aria-modal="true" aria-label="Search everything" @keydown="keys">
      <div class="palette-input">
        <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></svg>
        <input ref="box" v-model="q" type="search" aria-label="Search" placeholder="A player's name, account # or identity, a report, a crash place, a page…" autocomplete="off" aria-controls="palette-results" :aria-activedescendant="active >= 0 ? `palette-${active}` : null">
        <kbd>Esc</kbd>
      </div>
      <div class="palette-scopes" role="group" aria-label="Only">
        <button v-for="[id, label] in SCOPES" :key="id" type="button" :aria-pressed="String(scope === id)" @click="scope = id; box?.focus()">{{ label }}</button>
      </div>
      <div id="palette-results" class="palette-results" role="listbox" aria-label="Results">
        <template v-for="g in groups" :key="g.title">
          <div class="palette-group">{{ g.title }}</div>
          <RouterLink
            v-for="r in g.items" :id="`palette-${r.n}`" :key="r.n" :to="r.to" role="option" class="palette-item"
            :aria-selected="String(r.n === active)" @mouseenter="active = r.n" @click="emit('close')"
          >
            <span class="palette-kind" :class="r.tone" aria-hidden="true">{{ r.kind }}</span>
            <span class="grow palette-text"><b>{{ r.title }}</b><span class="small muted">{{ r.sub }}</span></span>
            <span v-if="r.meta" class="mono small muted nowrap">{{ r.meta }}</span>
          </RouterLink>
        </template>
        <div v-if="!flat.length" class="empty">{{ q.trim() ? (busy ? 'Searching…' : 'Nothing found.') : 'Type to search, or pick a page.' }}</div>
      </div>
      <div class="palette-foot small muted">
        <span><kbd>↑↓</kbd> move</span><span><kbd>Enter</kbd> open</span><span><kbd>Tab</kbd> next kind</span>
        <span class="grow" style="text-align: right">Players by name, account # or identity · crash places like +0x113582</span>
      </div>
    </div>
  </div>
</template>

<script setup>
// Search everything (the admin redesign): players, reports, support conversations and crash
// places from /api/search, and the admin UI's own pages, in one list; the keyboard moves
// through it. Opened from the top bar, Ctrl+K or "/".
import { computed, nextTick, onMounted, ref, watch } from 'vue';
import { useRouter } from 'vue-router';
import { api } from '../lib/api.js';
import { features } from '../lib/features.js';
import { fmt } from '../lib/fmt.js';
import { ROADMAP_PAGES, SECTIONS, pagePath } from '../router.js';

const emit = defineEmits(['close']);
const router = useRouter();
const SCOPES = [['all', 'Everything'], ['players', 'Players'], ['reports', 'Reports and support'], ['crashes', 'Crashes'], ['pages', 'Pages']];
const q = ref('');
const scope = ref('all');
const box = ref(null);
const found = ref(null);
const busy = ref(false);
const active = ref(0);
onMounted(() => nextTick(() => box.value?.focus()));

// Asked a moment after typing stops; an answer for an older text is dropped.
let timer = 0;
let asked = 0;
watch(q, text => {
  clearTimeout(timer);
  const t = text.trim();
  if (!t) {
    found.value = null;
    return;
  }
  busy.value = true;
  timer = setTimeout(async () => {
    const mine = ++asked;
    try {
      const v = await api('GET', `/search?q=${encodeURIComponent(t)}`);
      if (mine === asked) found.value = v;
    } catch {
      if (mine === asked) found.value = null;
    } finally {
      if (mine === asked) busy.value = false;
    }
  }, 180);
});

const pages = computed(() => {
  const t = q.value.trim().toLowerCase();
  const all = SECTIONS.flatMap(sec => sec.pages
    .filter(([id]) => !ROADMAP_PAGES.includes(id) || features.roadmap)
    .map(([id, label]) => ({ to: pagePath(id), title: label === sec.label ? label : `${sec.label} › ${label}`, words: `${sec.label} ${label} ${id}`.toLowerCase() })));
  return t ? all.filter(p => t.split(/\s+/).every(w => p.words.includes(w))).slice(0, 6) : all.slice(0, 8);
});

const groups = computed(() => {
  const f = found.value || {};
  const want = id => scope.value === 'all' || scope.value === id;
  const out = [];
  if (want('players') && f.players?.length) {
    out.push({ title: 'PLAYERS', items: f.players.map(p => ({
      kind: 'PL', tone: 'ok', to: `/players/${encodeURIComponent(p.server)}/${p.id}`, title: p.name,
      sub: [`#${p.id}`, p.online ? 'online now' : p.last_seen ? `seen ${fmt.ago(p.last_seen)}` : 'never seen', p.accounts > 1 ? `${p.accounts} accounts` : ''].filter(Boolean).join(' · '),
      meta: p.banned_accounts ? 'banned' : '',
    })) });
  }
  if (want('reports') && (f.reports?.length || f.support?.length)) {
    out.push({ title: 'REPORTS AND SUPPORT', items: [
      ...(f.reports || []).map(r => ({
        kind: 'RE', tone: 'warn', to: `/reports/${r.id}`, title: r.comment || (Array.isArray(r.problems) && r.problems.length ? r.problems.join(', ') : 'A report'),
        sub: `Report from ${r.name} · ${fmt.ago(r.at)}`, meta: r.status,
      })),
      ...(f.support || []).map(t => ({
        kind: 'SU', tone: 'info', to: `/support/${t.identity}`, title: `Support with ${t.name}`, sub: `Last message ${fmt.ago(t.at)}`, meta: t.status,
      })),
    ] });
  }
  if (want('crashes') && f.crashes?.length) {
    out.push({ title: 'CRASHES, 30 DAYS', items: f.crashes.map(c => ({
      kind: 'CR', tone: 'bad', to: { path: '/crashes', query: { place: c.place } }, title: c.place,
      sub: `${c.count} crashes · ${c.players} players · last ${fmt.ago(c.last)}`, meta: '',
    })) });
  }
  if (want('pages') && pages.value.length) {
    out.push({ title: 'PAGES', items: pages.value.map(p => ({ kind: '›', tone: '', to: p.to, title: p.title, sub: '', meta: '' })) });
  }
  let n = 0;
  for (const g of out) for (const r of g.items) r.n = n++;
  return out;
});
const flat = computed(() => groups.value.flatMap(g => g.items));
watch(flat, () => { active.value = flat.value.length ? 0 : -1; });

function keys(e) {
  if (e.key === 'Escape') {
    e.preventDefault();
    emit('close');
  } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const n = flat.value.length;
    if (n) active.value = (active.value + (e.key === 'ArrowDown' ? 1 : n - 1)) % n;
    nextTick(() => document.getElementById(`palette-${active.value}`)?.scrollIntoView({ block: 'nearest' }));
  } else if (e.key === 'Enter' && e.target === box.value) {
    const r = flat.value[active.value];
    if (r) {
      e.preventDefault();
      router.push(r.to);
      emit('close');
    }
  } else if (e.key === 'Tab' && e.target === box.value) {
    e.preventDefault();
    const i = SCOPES.findIndex(([id]) => id === scope.value);
    scope.value = SCOPES[(i + (e.shiftKey ? SCOPES.length - 1 : 1)) % SCOPES.length][0];
  }
}
</script>
