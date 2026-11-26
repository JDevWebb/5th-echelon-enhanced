import { createRouter, createWebHashHistory } from 'vue-router';

// The side menu: eight sections (the admin redesign, 0.5.7), each opening its first page; a
// section of several pages shows them as tabs at the top of each (PageTop). Icons: SVG shapes,
// 24 × 24, stroked.
const ICON = {
  inbox: '<path d="M3 13h5l2 3h4l2-3h5"/><path d="M5 5h14l2 8v6H3v-6z"/>',
  players: '<circle cx="9" cy="8" r="3.5"/><path d="M2.5 20c.8-3.6 3.4-5.5 6.5-5.5s5.7 1.9 6.5 5.5"/><path d="M16 4.5a3.5 3.5 0 0 1 0 7M18.5 14.8c1.6.8 2.6 2.5 3 5.2"/>',
  support: '<path d="M4 5h16v11H9l-4 4v-4H4z"/><path d="M8 9h8M8 12.5h5"/>',
  reports: '<path d="M5 4h10l4 4v12H5z"/><path d="M15 4v4h4M8.5 12.5h7M8.5 16h5"/>',
  moderation: '<path d="M4 5h16v11H9l-4 4v-4H4z"/><path d="M12 8v3.5M12 13.5h.01"/>',
  overview: '<rect x="3" y="3" width="7" height="8" rx="1.5"/><rect x="14" y="3" width="7" height="5" rx="1.5"/><rect x="14" y="12" width="7" height="9" rx="1.5"/><rect x="3" y="15" width="7" height="6" rx="1.5"/>',
  servers: '<rect x="3" y="4" width="18" height="6" rx="2"/><rect x="3" y="14" width="18" height="6" rx="2"/><path d="M7 7h.01M7 17h.01"/>',
  live: '<circle cx="12" cy="12" r="2.5"/><path d="M7.8 7.8a6 6 0 0 0 0 8.4M16.2 7.8a6 6 0 0 1 0 8.4M4.9 4.9a10 10 0 0 0 0 14.2M19.1 4.9a10 10 0 0 1 0 14.2"/>',
  sessions: '<circle cx="12" cy="12" r="8.5"/><path d="M12 7v5l3.5 2"/>',
  network: '<circle cx="12" cy="5" r="2"/><circle cx="5" cy="19" r="2"/><circle cx="19" cy="19" r="2"/><path d="M12 7v4M12 11l-6 6M12 11l6 6"/>',
  crashes: '<path d="M12 3 3.5 18h17z"/><path d="M12 10v4M12 16.5h.01"/>',
  updates: '<path d="M20 12a8 8 0 1 1-2.3-5.6"/><path d="M20 4v5h-5"/>',
  roadmap: '<path d="M4 19V5M4 5h11l-2 3.5L15 12H4"/><path d="M15 19h5M18 16l2 3-2 3"/>',
  alerts: '<path d="M12 3.5 21.5 20h-19z"/><path d="M12 10v4.5M12 17.5h.01"/>',
  security: '<path d="M12 3 19 6v6c0 4.5-3 7.5-7 9-4-1.5-7-4.5-7-9V6z"/><path d="m9 12 2 2 4-4"/>',
  matches: '<path d="M4 5h16M4 12h16M4 19h10"/><circle cx="18" cy="19" r="2"/>',
  review: '<path d="M5 4h14v16H5z"/><path d="m8.5 12 2.5 2.5 4.5-5"/>',
  beta: '<path d="M9 3h6M10 3v6l-5 9a2 2 0 0 0 1.8 3h10.4a2 2 0 0 0 1.8-3l-5-9V3"/><path d="M7.5 15h9"/>',
  home: '<path d="M3.5 11 12 4l8.5 7"/><path d="M6 9.5V20h12V9.5"/><path d="M10 20v-5h4v5"/>',
  health: '<path d="M3 12h4l2-5 4 10 2-5h6"/>',
};
export const SECTIONS = [
  { id: 'home', label: 'Home', icon: ICON.home, pages: [['home', 'Home']] },
  { id: 'triage', label: 'Triage', icon: ICON.inbox, pages: [['inbox', 'Everything waiting'], ['support', 'Support'], ['reports', 'Player reports'], ['moderation', 'Chat and names']] },
  { id: 'players', label: 'Players', icon: ICON.players, pages: [['players', 'Players']] },
  { id: 'matches', label: 'Matches and replays', icon: ICON.matches, pages: [['live', 'Live now'], ['matches', 'Matches'], ['sessions', 'Sessions'], ['review', 'Data review'], ['replays', 'Replays']] },
  { id: 'health', label: 'Game health', icon: ICON.health, pages: [['health', 'Summary'], ['crashes', 'Crashes']] },
  { id: 'network', label: 'Network', icon: ICON.network, pages: [['overview', 'Overview'], ['servers', 'Servers'], ['network', 'Traffic'], ['bandwidth', 'Bandwidth'], ['activity', 'Activity']] },
  { id: 'releases', label: 'Releases and beta', icon: ICON.updates, pages: [['updates', 'Releases'], ['beta', 'Beta'], ['roadmap', 'Roadmap']] },
  { id: 'admin', label: 'Admin and security', icon: ICON.security, pages: [['security', 'Admins and sign-in'], ['audit', 'Audit log'], ['alerts', 'Alerts']] },
];
/** Pages only a coordinator keeping a roadmap has (the community network's): Support and Roadmap. */
export const ROADMAP_PAGES = ['support', 'roadmap'];
/** A page's path, by its id: the first part of its path. */
export const pagePath = id => `/${id}`;
/** Detail pages, by the first part of their path: the page whose tab they light. */
const DETAIL = { match: 'matches', replay: 'replays', triage: 'inbox' };
/** The section and page the path's first part `page` belongs to. */
export function placeOf(page) {
  const id = DETAIL[page] || page || 'home';
  const section = SECTIONS.find(sec => sec.pages.some(([p]) => p === id));
  return { section, page: id };
}

export const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: '/', redirect: '/home' },
    { path: '/home', component: () => import('./views/Home.vue') },
    { path: '/health', component: () => import('./views/Health.vue') },
    { path: '/triage', redirect: '/inbox' },
    { path: '/inbox', component: () => import('./views/Inbox.vue') },
    { path: '/overview', component: () => import('./views/Overview.vue') },
    { path: '/servers', component: () => import('./views/Servers.vue') },
    { path: '/servers/:id', component: () => import('./views/ServerDetail.vue'), props: true },
    { path: '/bandwidth', component: () => import('./views/Bandwidth.vue') },
    { path: '/live', component: () => import('./views/Live.vue') },
    { path: '/match/:server/:room/:since', component: () => import('./views/Match.vue'), props: true },
    { path: '/matches', component: () => import('./views/Matches.vue') },
    { path: '/review', component: () => import('./views/Review.vue') },
    { path: '/sessions', component: () => import('./views/Sessions.vue') },
    { path: '/replays', component: () => import('./views/Replays.vue') },
    { path: '/replay/files', component: () => import('./views/Replay.vue') },
    { path: '/replay/:server/:player/:id', component: () => import('./views/Replay.vue'), props: true },
    { path: '/players', component: () => import('./views/Players.vue') },
    { path: '/players/:server/:id', component: () => import('./views/Player.vue') },
    { path: '/alerts', component: () => import('./views/Alerts.vue') },
    { path: '/crashes', component: () => import('./views/Crashes.vue') },
    { path: '/reports', component: () => import('./views/Reports.vue') },
    { path: '/reports/:id', component: () => import('./views/Reports.vue') },
    { path: '/activity', component: () => import('./views/Playlists.vue') },
    { path: '/network', component: () => import('./views/Network.vue') },
    { path: '/updates', component: () => import('./views/Updates.vue') },
    { path: '/roadmap', component: () => import('./views/Roadmap.vue') },
    { path: '/support', component: () => import('./views/Support.vue') },
    { path: '/support/:identity', component: () => import('./views/Support.vue') },
    { path: '/moderation', component: () => import('./views/Moderation.vue') },
    { path: '/beta', component: () => import('./views/Beta.vue') },
    { path: '/security', component: () => import('./views/Security.vue') },
    { path: '/audit', component: () => import('./views/Audit.vue') },
    { path: '/:rest(.*)*', redirect: '/home' },
  ],
});
