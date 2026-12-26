<template>
  <span class="user-avatar" :style="avatarStyle" :aria-hidden="true">{{ initials }}</span>
</template>

<script setup>
import { computed } from 'vue'

const PALETTE = [
  'var(--app-avatar-1)',
  'var(--app-avatar-2)',
  'var(--app-avatar-3)',
  'var(--app-avatar-4)',
  'var(--app-avatar-5)',
  'var(--app-avatar-6)',
]

const props = defineProps({
  name: { type: String, default: '' },
  size: { type: Number, default: 28 },
})

const initials = computed(() => {
  const raw = String(props.name || '').trim()
  if (!raw) return '?'
  // 中文取首字，英文取首字母大写
  const first = raw[0]
  return /[a-zA-Z]/.test(first) ? first.toUpperCase() : first
})

const avatarStyle = computed(() => {
  const raw = String(props.name || 'u')
  let hash = 0
  for (let i = 0; i < raw.length; i += 1) {
    hash = (hash * 31 + raw.charCodeAt(i)) >>> 0
  }
  const fontSize = Math.max(11, Math.round(props.size * 0.44))
  return {
    width: `${props.size}px`,
    height: `${props.size}px`,
    fontSize: `${fontSize}px`,
    background: PALETTE[hash % PALETTE.length],
  }
})
</script>
