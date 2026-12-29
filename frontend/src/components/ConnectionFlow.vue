<template>
  <div class="flow-cell" :class="{ 'mobile-flow': mobile }">
    <div class="flow-endpoint">
      <span v-if="mobile" class="mobile-flow-label">{{ t('connLogs.fromLabel') }}</span>
      <CopyableId :value="row.from_id" dim />
      <span v-if="fromMeta" class="flow-meta" :title="fromMeta">{{ fromMeta }}</span>
    </div>
    <span class="flow-arrow"><t-icon name="arrow-right" size="13px" /></span>
    <div class="flow-endpoint">
      <span v-if="mobile" class="mobile-flow-label">{{ t('connLogs.toLabel') }}</span>
      <CopyableId :value="row.rid" />
      <span v-if="toMeta" class="flow-meta" :title="toMeta">{{ toMeta }}</span>
    </div>
  </div>
</template>

<script setup>
import { computed } from 'vue'
import { t } from '../i18n'
import CopyableId from './CopyableId.vue'

const props = defineProps({
  row: { type: Object, required: true },
  mobile: { type: Boolean, default: false },
})

function metaText(...values) {
  const parts = []
  for (const value of values) {
    const text = String(value || '').trim()
    if (text && !parts.includes(text)) parts.push(text)
  }
  return parts.join(' · ')
}

const fromMeta = computed(() =>
  metaText(props.row.from_hostname, props.row.from_alias, props.row.from_remark),
)
const toMeta = computed(() => metaText(props.row.hostname, props.row.alias, props.row.remark))
</script>
