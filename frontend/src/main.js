import { createApp } from 'vue'
import TDesign from 'tdesign-vue-next'
import 'tdesign-vue-next/es/style/index.css'
import './styles.css'
import { initTheme } from './theme'
import { initI18n } from './i18n'
import App from './App.vue'
import router from './router'
import TIcon from './components/TIcon.vue'

initTheme()
initI18n()
const app = createApp(App)
app.use(TDesign)
app.component('TIcon', TIcon)
app.use(router).mount('#app')
