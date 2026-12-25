<template>
  <div class="inline-error" role="alert">
    <t-icon name="error-circle" size="16px" />
    <span class="inline-error-text">{{ message }}</span>
    <t-button variant="text" theme="primary" size="small" @click="$emit('retry')">
      {{ retryText || t('common.retry') }}
    </t-button>
  </div>
</template>

<script setup>
import { t } from '../i18n'

defineProps({
  message: { type: String, default: '' },
  retryText: { type: String, default: '' },
})
defineEmits(['retry'])
</script>
