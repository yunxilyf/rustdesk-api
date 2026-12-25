// 控制台与 /web/ 同源，退出或会话失效时一并清理网页远控保存的凭据。
export const AUTH_CHANNEL_NAME = 'rustdesk-auth'
export const AUTH_LOGOUT_STORAGE_KEY = 'rd:auth_logout'

export function clearWebClientSession() {
  try {
    const raw = window.localStorage.getItem('rd:local')
    if (raw) {
      const data = JSON.parse(raw)
      if (data && typeof data === 'object') {
        for (const key of ['access_token', 'user_info', 'verifier', 'uuid', 'key', 'sessionId', 'userInfo']) {
          delete data[key]
        }
        window.localStorage.setItem('rd:local', JSON.stringify(data))
      }
    }
    const remove = []
    for (let i = 0; i < window.localStorage.length; i += 1) {
      const key = window.localStorage.key(i)
      if (key === 'rd:peers' || key === 'rd:options' || (key && key.startsWith('rd:peer:'))) remove.push(key)
    }
    remove.forEach((key) => window.localStorage.removeItem(key))
  } catch (e) {
    /* localStorage 不可用或格式异常时忽略 */
  }
}

export function broadcastAuthLogout() {
  const ts = Date.now()
  try {
    window.localStorage.setItem(AUTH_LOGOUT_STORAGE_KEY, String(ts))
  } catch (e) {
    /* ignore */
  }
  if (typeof window.BroadcastChannel === 'function') {
    try {
      const channel = new window.BroadcastChannel(AUTH_CHANNEL_NAME)
      channel.postMessage({ type: 'logout', ts })
      channel.close()
    } catch (e) {
      /* ignore */
    }
  }
}
