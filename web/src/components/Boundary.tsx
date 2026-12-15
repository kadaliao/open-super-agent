import { Component, type ReactNode } from 'react'
import { t } from '../i18n'
import './chat-tools.css'

// 界面出错不白屏：各块（侧栏、对话、右栏、讨论串、设置、各个页面）自己兜住渲染时的错误，
// 显示一句话和“重新加载”，别的块照常能用。resetKey 变了（换了对话、换了页面）就再试一次。
//
// 发了新版以后，开着的旧页面按需加载分块时取不到（文件名带哈希，旧的已经没了）：自动刷新一次换上新版。
// 一小时内只自动刷一次，免得服务器上的文件真的缺了时一直刷。

const RELOADED = 'osa.chunkReload'

export function isChunkError(e: unknown) {
  const msg = String((e as any)?.message || e || '')
  return /Failed to fetch dynamically imported module|error loading dynamically imported module|Importing a module script failed|Unable to preload CSS|Loading chunk .* failed/i.test(msg)
}

// 取不到分块：一小时内没自动刷过就刷一次，返回刷没刷
export function reloadForChunk(): boolean {
  try {
    const last = Number(sessionStorage.getItem(RELOADED) || 0)
    if (Date.now() - last < 3600_000) return false
    sessionStorage.setItem(RELOADED, String(Date.now()))
  } catch { /* 无痕窗口：照样刷 */ }
  location.reload()
  return true
}

// Vite 预加载分块失败时发这个事件（import() 失败的那一下也会走到下面的 Boundary）
if (typeof window !== 'undefined') {
  window.addEventListener('vite:preloadError', e => { if (reloadForChunk()) e.preventDefault() })
}

type Props = { children: ReactNode; resetKey?: unknown; main?: boolean }
type State = { error: Error | null; key: unknown }

export default class Boundary extends Component<Props, State> {
  state: State = { error: null, key: this.props.resetKey }

  static getDerivedStateFromError(error: Error) {
    return { error }
  }

  static getDerivedStateFromProps(p: Props, s: State) {
    return p.resetKey !== s.key ? { error: null, key: p.resetKey } : null
  }

  componentDidCatch(error: Error) {
    console.error(error)
    if (isChunkError(error)) reloadForChunk()
  }

  render() {
    const e = this.state.error
    if (!e) return this.props.children
    const box = (
      <div className="boundary" role="alert">
        <p>{isChunkError(e) ? t('界面有新版本，这一块没加载出来。') : t('这一块界面出错了，别的地方还能用。')}</p>
        {!isChunkError(e) && <code>{String(e.message || e).slice(0, 200)}</code>}
        <button className="btn primary" onClick={() => location.reload()}>{t('重新加载')}</button>
      </div>
    )
    return this.props.main ? <main className="chat boundary-main">{box}</main> : box
  }
}
