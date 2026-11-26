<template>
  <div class="shell">
    <nav class="sidenav" aria-label="Pages">
      <div class="side-brand">
        <span class="mark" aria-hidden="true"><i></i><i></i><i></i><i></i><i></i></span>
        <span class="word"><b>5th Echelon</b><span>Admin</span></span>
      </div>
      <RouterLink v-for="sec in SECTIONS" :key="sec.id" :to="pagePath(sec.pages[0][0])" class="side-link" :aria-current="current === sec.id ? 'page' : null">
        <svg viewBox="0 0 24 24" aria-hidden="true" v-html="sec.icon"></svg>
        <span>{{ sec.label }}</span>
        <b v-if="badge(sec.id)" class="count" :class="badge(sec.id).tone" :aria-label="badge(sec.id).label">{{ badge(sec.id).n }}</b>
      </RouterLink>
      <div class="side-foot">
        <span v-if="version" class="mono">Coordinator {{ version }}</span>
        <span><i class="dot" :class="serversDown ? 'bad' : 'ok'"></i> {{ serversLine }}</span>
      </div>
    </nav>
    <div class="body">
      <header class="topbar">
        <button type="button" class="search" aria-haspopup="dialog" @click="searching = true">
          <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></svg>
          <span class="grow">Search players, matches, reports, crashes…</span>
          <kbd title="Ctrl+K or / to search">Ctrl K</kbd>
        </button>
        <span class="online"><i class="dot ok"></i> {{ fmt.n(playing) }} playing now</span>
        <LiveBadge />
        <button type="button" class="ghost icon" :title="`Colours: ${themeLabel}. Click for ${nextLabel}.`" :aria-label="`Colours: ${themeLabel}; switch to ${nextLabel}`" @click="nextTheme">
          <svg viewBox="0 0 24 24" aria-hidden="true">
            <template v-if="theme === 'light'"><circle cx="12" cy="12" r="4" /><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" /></template>
            <path v-else-if="theme === 'dark'" d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5z" />
            <template v-else><rect x="3" y="4" width="18" height="13" rx="2" /><path d="M8 21h8M12 17v4" /></template>
          </svg>
        </button>
        <div class="me">
          <span class="avatar" aria-hidden="true">{{ (session.info?.username || '?').slice(0, 2) }}</span>
          <span class="me-name">{{ session.info?.username }}</span>
          <button class="ghost small" type="button" @click="session.signOut()">Sign out</button>
        </div>
      </header>
      <SearchPalette v-if="searching" @close="searching = false" />
      <main class="main">
        <RouterView v-slot="{ Component }">
          <component :is="Component" />
        </RouterView>
      </main>
    </div>
  </div>
</template>

<script setup>
// The frame: the side menu's eight sections (the icons are router.js's own constants, hence
// v-html), the top bar (search everything, who's playing, live, colours, the admin), then the page.
import { computed, onMounted, onUnmounted, ref } from 'vue';
import { useRoute } from 'vue-router';
import LiveBadge from '../components/LiveBadge.vue';
import SearchPalette from '../components/SearchPalette.vue';
import { SECTIONS, pagePath, placeOf } from '../router.js';
import { api } from '../lib/api.js';
import { live } from '../lib/live.js';
import { features } from '../lib/features.js';
import { fmt } from '../lib/fmt.js';
import { session } from '../lib/session.js';
import { THEMES, nextTheme, theme } from '../lib/theme.js';

// Colours: System, Light or Dark, a click stepping through them.
const label = id => THEMES.find(([t]) => t === id)?.[1] || 'System';
const themeLabel = computed(() => label(theme.value));
const nextLabel = computed(() => label(THEMES[(THEMES.findIndex(([t]) => t === theme.value) + 1) % THEMES.length][0]));

// The Roadmap and Support pages only where the coordinator keeps them (the community network's).
const hasRoadmap = ref(false);
onMounted(async () => {
  try {
    hasRoadmap.value = (await api('GET', '/me')).roadmap === true;
    features.roadmap = hasRoadmap.value;
  } catch {
    // Left out: the page answers nothing without it.
  }
});
const route = useRoute();
const current = computed(() => placeOf(route.path.split('/')[1]).section?.id);

const o = computed(() => live.overview || {});
const alerts = computed(() => o.value.alerts || []);
// The Inbox's count: what's waiting on an admin (crashes to look at are on its page).
const waiting = computed(() => (o.value.support_open || 0) + (o.value.open_reports || 0) + (o.value.chat_reports || 0) + alerts.value.length);
// Triage: everything waiting on an admin; Admin and security: the open alerts.
function badge(id) {
  const n = { triage: waiting.value, admin: alerts.value.length }[id] || 0;
  if (!n) return null;
  const tone = id === 'triage' ? 'hot' : alerts.value.some(a => a.level === 'bad') ? 'bad' : '';
  return { n, tone, label: `${n} ${id === 'triage' ? 'waiting on you' : 'open alerts'}` };
}
const version = computed(() => o.value.coordinator?.version || '');
const servers = computed(() => o.value.servers || []);
const up = computed(() => servers.value.filter(sv => sv.online));
const serversDown = computed(() => servers.value.length - up.value.length);
const serversLine = computed(() => (!servers.value.length ? 'No servers yet' : serversDown.value ? `${serversDown.value} of ${servers.value.length} servers down` : `${servers.value.length} servers up`));
const playing = computed(() => up.value.reduce((n, sv) => n + (sv.metrics?.players?.online || 0), 0));

// Search everything (components/SearchPalette.vue): Ctrl+K anywhere, or "/" outside a field.
const searching = ref(false);
function slash(e) {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
    e.preventDefault();
    searching.value = true;
    return;
  }
  if (e.key !== '/' || e.ctrlKey || e.metaKey || e.altKey) return;
  const t = e.target;
  if (t && (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName))) return;
  e.preventDefault();
  searching.value = true;
}
onMounted(() => window.addEventListener('keydown', slash));
onUnmounted(() => window.removeEventListener('keydown', slash));
</script>
