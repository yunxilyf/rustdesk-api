<template>
  <span v-if="label" class="os-badge" :title="label">
    <span class="os-badge-icon" :class="`os-${kind}`" aria-hidden="true">
      <svg v-if="kind === 'windows'" viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
        <path d="M3 12V6.75l6-1.32v6.48zm17-9v8.75l-10 .15V5.21zM3 13l6 .09v6.81l-6-1.15zm17 .25V22l-10-1.91V13.1z" />
      </svg>
      <svg v-else-if="kind === 'apple'" viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
        <path d="M18.71 19.5c-.83 1.24-1.71 2.45-3.05 2.47c-1.34.03-1.77-.79-3.29-.79c-1.53 0-2 .77-3.27.82c-1.31.05-2.3-1.32-3.14-2.53C4.25 17 2.94 12.45 4.7 9.39c.87-1.52 2.43-2.48 4.12-2.51c1.28-.02 2.5.87 3.29.87c.78 0 2.26-1.07 3.81-.91c.65.03 2.47.26 3.64 1.98c-.09.06-2.17 1.28-2.15 3.81c.03 3.02 2.65 4.03 2.68 4.04c-.03.07-.42 1.44-1.38 2.83M13 3.5c.73-.83 1.94-1.46 2.94-1.5c.13 1.17-.34 2.35-1.04 3.19c-.69.85-1.83 1.51-2.95 1.42c-.15-1.15.41-2.35 1.05-3.11" />
      </svg>
      <svg v-else-if="kind === 'linux'" viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
        <path d="M14.62 8.35c-.42.28-1.75 1.04-1.95 1.19c-.39.31-.75.29-1.14-.01c-.2-.16-1.53-.92-1.95-1.19c-.48-.31-.45-.7.08-.92c1.64-.69 3.28-.64 4.91.03c.49.21.51.6.05.9m7.22 7.28c-.93-2.09-2.2-3.99-3.84-5.66a4.3 4.3 0 0 1-1.06-1.88c-.1-.33-.17-.67-.24-1.01c-.2-.88-.29-1.78-.7-2.61c-.73-1.58-2-2.4-3.84-2.47c-1.81.05-3.16.81-3.95 2.4c-.21.43-.36.88-.46 1.34c-.17.76-.32 1.55-.5 2.32c-.15.65-.45 1.21-.96 1.71c-1.61 1.57-2.9 3.37-3.88 5.35c-.14.29-.28.58-.37.88c-.19.66.29 1.12.99.96c.44-.09.88-.18 1.3-.31c.41-.15.57-.05.67.35c.65 2.15 2.07 3.66 4.24 4.5c4.12 1.56 8.93-.66 9.97-4.58c.07-.27.17-.37.47-.27c.46.14.93.24 1.4.35c.49.09.85-.16.92-.64c.03-.26-.06-.49-.16-.73" />
      </svg>
      <svg v-else-if="kind === 'harmony'" viewBox="0 0 256 256" width="20" height="20" fill="currentColor">
        <path transform="translate(128 130) scale(0.198) translate(-499.5 -425.5)" d="M76.360783 474.263876h92.243858q8.385805 54.973612 32.611465 103.424932H101.518198q-17.703367-48.451319-25.157415-103.424932z m753.790718 0h92.243858q-7.454049 54.973612-25.157415 103.424932H797.540036q24.22566-48.451319 32.611465-103.424932zM330.730209 714.656961H187.239763q-33.543221-36.33849-56.837124-76.404004h110.878981q19.566879 22.362147 41.929026 41.929027t47.519563 34.474977z m480.78617 0H668.025933q50.314832-29.816197 89.448589-76.404004h110.878981q-23.293904 40.065514-56.837124 76.404004z m-554.394905 60.564149h484.513194q-52.178344 36.33849-113.674249 55.905369t-128.582348 19.566879q-67.086442 0-128.582348-19.566879t-113.674249-55.905369z m668.069154-349.408553h-91.312102q0-91.312102-45.190173-168.181984T666.628298 136.036397Q589.758417 91.312102 499.378071 91.312102T332.127843 136.036397q-76.869882 44.724295-122.060054 121.594176T164.877616 425.812557H73.565514q0-115.537762 57.303003-213.372157T286.005914 57.303003Q383.840309 0 499.378071 0t213.372156 57.303003Q810.584622 114.606005 867.887625 212.4404T925.190628 425.812557z" />
      </svg>
      <svg v-else-if="kind === 'android'" viewBox="0 0 24 24" width="14" height="14" fill="currentColor">
        <path d="M16.61 15.15c-.46 0-.84-.37-.84-.83s.38-.82.84-.82s.84.36.84.82s-.38.83-.84.83m-9.2 0c-.46 0-.84-.37-.84-.83s.38-.82.84-.82s.83.36.83.82s-.37.83-.83.83m9.5-5.01l1.67-2.88c.09-.17.03-.38-.13-.47c-.17-.1-.38-.04-.45.13l-1.71 2.91A10.15 10.15 0 0 0 12 8.91c-1.53 0-3 .33-4.27.91L6.04 6.91a.334.334 0 0 0-.47-.13c-.17.09-.22.3-.13.47l1.66 2.88C4.25 11.69 2.29 14.58 2 18h20c-.28-3.41-2.23-6.3-5.09-7.86" />
      </svg>
      <svg v-else viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.4">
        <rect x="2" y="2.5" width="12" height="8.5" rx="1.5" />
        <path d="M6 13.5h4M8 11v2.5" stroke-linecap="round" />
      </svg>
    </span>
    <span class="os-badge-text">{{ label }}</span>
  </span>
  <span v-else class="muted">-</span>
</template>

<script setup>
import { computed } from 'vue'

const props = defineProps({
  os: { type: String, default: '' },
})

const label = computed(() => String(props.os || '').trim())

const kind = computed(() => {
  const s = label.value.toLowerCase()
  if (!s) return 'other'
  // Darwin 包含 "win"，必须先判断 Apple，否则 macOS 会被误判成 Windows。
  if (s.includes('mac') || s.includes('darwin') || s.includes('ios') || s.includes('os x')) return 'apple'
  if (s.includes('win')) return 'windows'
  if (s.includes('harmony') || s.includes('hongmeng') || s.includes('hmos') || s.includes('鸿蒙')) return 'harmony'
  if (s.includes('android')) return 'android'
  if (
    s.includes('linux') ||
    s.includes('ubuntu') ||
    s.includes('debian') ||
    s.includes('centos') ||
    s.includes('fedora') ||
    s.includes('suse') ||
    s.includes('redhat') ||
    s.includes('red hat') ||
    s.includes('rocky') ||
    s.includes('manjaro') ||
    s.includes('arch') ||
    s.includes('alpine') ||
    s.includes('kali') ||
    s.includes('deepin') ||
    s.includes('kylin') ||
    s.includes('opensuse') ||
    s.includes('oracle') ||
    s.includes('gentoo')
  ) {
    return 'linux'
  }
  return 'other'
})
</script>
