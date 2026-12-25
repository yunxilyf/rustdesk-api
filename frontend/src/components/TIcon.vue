<script setup>
// TDesign 的字符串图标默认从第三方 CDN 加载 SVG sprite；这里统一改为随控制台
// 一起构建的本地 sprite，避免在严格 CSP 下丢图标或引入外部脚本依赖。
import { Icon } from 'tdesign-icons-vue-next'

defineOptions({ inheritAttrs: false })
</script>

<template>
  <Icon v-bind="$attrs" :load-default-icons="false" />
</template>
