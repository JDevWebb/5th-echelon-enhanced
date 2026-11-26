<template>
  <div class="page-head">
    <div class="title-row">
      <div class="titles">
        <h1>{{ title }}</h1>
        <p v-if="sub" class="lead" :title="sub">{{ sub }}</p>
      </div>
      <div v-if="$slots.default" class="head-actions"><slot /></div>
    </div>
    <nav v-if="shownTabs.length > 1" class="tabs" :aria-label="`${tabsLabel || section?.label || title} pages`">
      <RouterLink v-for="[to, label, on] in shownTabs" :key="to" :to="to" :aria-current="on ? 'page' : null">{{ label }}</RouterLink>
    </nav>
    <div v-if="$slots.stats" class="band"><slot name="stats" /></div>
  </div>
</template>

<script setup>
// A page's head: its name and, in a line, what it's for; its main actions on the right; its
// section's pages as tabs (router.js's SECTIONS; a page may give its own); then its key numbers
// as tiles. Who's signed in and the live state are in the top bar.
import { computed } from 'vue';
import { useRoute } from 'vue-router';
import { features } from '../lib/features.js';
import { ROADMAP_PAGES, pagePath, placeOf } from '../router.js';

const props = defineProps({ title: String, sub: String, tabs: Array, tabsLabel: String });
const route = useRoute();
const place = computed(() => placeOf(route.path.split('/')[1]));
const section = computed(() => place.value.section);
const shownTabs = computed(() => {
  if (props.tabs) return props.tabs.map(([to, label]) => [to, label, route.path === to]);
  return (section.value?.pages || [])
    .filter(([id]) => !ROADMAP_PAGES.includes(id) || features.roadmap)
    .map(([id, label]) => [pagePath(id), label, place.value.page === id]);
});
</script>
