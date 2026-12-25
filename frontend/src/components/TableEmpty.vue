<template>
  <div class="empty-state table-empty">
    <div class="empty-state-icon"><t-icon :name="icon" size="18px" /></div>
    <div class="empty-state-title">{{ title }}</div>
    <div v-if="hint" class="empty-state-hint">{{ hint }}</div>
    <t-button v-if="actionText" theme="primary" size="small" @click="$emit('action')">
      {{ actionText }}
    </t-button>
  </div>
</template>

<script setup>
defineProps({
  icon: { type: String, default: 'file' },
  title: { type: String, default: '' },
  hint: { type: String, default: '' },
  actionText: { type: String, default: '' },
})
defineEmits(['action'])
</script>
