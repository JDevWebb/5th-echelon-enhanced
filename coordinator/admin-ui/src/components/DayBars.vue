<template>
  <svg class="day-bars" :viewBox="`0 0 ${W} ${H}`" role="img" :aria-label="summary">
    <line :x1="PAD" :y1="BASE" :x2="W" :y2="BASE" class="axis" />
    <line v-for="g in grid" :key="g.v" :x1="PAD" :y1="g.y" :x2="W" :y2="g.y" class="grid" />
    <text v-for="g in grid" :key="`t${g.v}`" :x="PAD - 6" :y="g.y + 4" class="tick" text-anchor="end">{{ fmt.n(g.v) }}</text>
    <g v-for="b in bars" :key="b.day">
      <title>{{ b.title }}</title>
      <rect :x="b.x" :y="b.y" :width="b.w" :height="b.h" rx="3" :class="{ last: b.last }" />
      <text v-if="bars.length <= 14" :x="b.cx" :y="b.y - 5" class="value" text-anchor="middle">{{ fmt.n(b.v) }}</text>
      <text v-if="b.showLabel" :x="b.cx" :y="H - 4" class="tick" text-anchor="middle">{{ b.label }}</text>
    </g>
  </svg>
</template>

<script setup>
// A bar a day (Home, Game health): `days` from /api/home, `field` the number drawn, today's bar in
// the accent; `label` says each bar in its tooltip and the chart's description.
import { computed } from 'vue';
import { fmt } from '../lib/fmt.js';

const props = defineProps({ days: Array, field: String, label: Function });
const W = 600;
const H = 200;
const PAD = 34;
const TOP = 18;
const BASE = H - 22;
const max = computed(() => {
  const m = Math.max(1, ...props.days.map(d => d[props.field] || 0));
  const step = 10 ** Math.floor(Math.log10(m));
  return Math.ceil(m / step) * step;
});
const grid = computed(() => [0.5, 1].filter(f => Number.isInteger(max.value * f)).map(f => ({ v: max.value * f, y: BASE - (BASE - TOP) * f })));
const day = t => new Date(t * 1000).toLocaleDateString(undefined, { day: 'numeric', month: 'short', timeZone: 'UTC' });
const bars = computed(() => {
  const n = props.days.length;
  const slot = (W - PAD - 4) / n;
  const w = Math.max(3, slot * 0.68);
  const every = Math.ceil(n / 10);
  return props.days.map((d, i) => {
    const v = d[props.field] || 0;
    const h = Math.round(((BASE - TOP) * v) / max.value);
    const x = PAD + 4 + i * slot + (slot - w) / 2;
    return {
      day: d.day, v, x, w, h, y: BASE - h, cx: x + w / 2, last: i === n - 1,
      label: day(d.day), showLabel: (n - 1 - i) % every === 0,
      title: `${day(d.day)}: ${props.label ? props.label(d) : fmt.n(v)}`,
    };
  });
});
const summary = computed(() => bars.value.map(b => b.title).join('; '));
</script>
