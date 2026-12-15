import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react'
import { api, openChatOrThread, setRoutineDraft, setTeachDraft } from '../store'
import type { Message, Quote } from '../types'
import { t } from '../i18n'
import { notice } from './Dialog'
import { Icon } from '../icons'
import './chat-tools.css'

// 对话里消息下面的几样小工具：引用、朗读、“⋯”菜单、从回复做成技能 / 定时任务。

// ---------- 引用 ----------
// 网页上选中消息里的一段字，旁边冒出“引用”；手机上从消息的“⋯”菜单引用整条。
// 引用交给对应的输入框（主对话的、讨论串的），输入框上面显示出来，发出去时带上（meta.quote）
export type QuoteWhere = 'main' | 'thread'
export const quoteInto = (where: QuoteWhere, quote: Quote) =>
  window.dispatchEvent(new CustomEvent('osa-quote', { detail: { where, quote } }))

// 能引用的消息在根元素上标 data-message-id 和 data-quote（谁说的，你说的是空）
export const quotable = (m: Message, who: string) => ({ 'data-message-id': m.id, 'data-quote': who })

// 跳过去的那条消息闪一下
export function flash(el: HTMLElement) {
  el.classList.remove('flash')
  void el.offsetWidth   // 重新开始动画
  el.classList.add('flash')
  setTimeout(() => el.classList.remove('flash'), 1700)
}

const fine = typeof matchMedia !== 'undefined' && matchMedia('(pointer: fine)').matches

// 选中了一段字时浮在上面的“引用”按钮。root：在哪个滚动面板里选的算
export function QuotePopover({ root, where }: { root: React.RefObject<HTMLElement | null>; where: QuoteWhere }) {
  const [at, setAt] = useState<{ x: number; y: number; quote: Quote } | null>(null)
  useEffect(() => {
    if (!fine) return   // 手机上选字有系统的菜单，从“⋯”菜单引用整条
    let timer = 0
    const check = () => {
      const sel = getSelection()
      const el = root.current
      if (!sel || sel.isCollapsed || !sel.rangeCount || !el) return setAt(null)
      const host = (n: Node | null) => (n instanceof Element ? n : n?.parentElement)?.closest<HTMLElement>('[data-quote]')
      const a = host(sel.anchorNode), b = host(sel.focusNode)
      const bar = (n: Node | null) => !!(n instanceof Element ? n : n?.parentElement)?.closest('.msg-actions')
      if (!a || a !== b || !el.contains(a) || bar(sel.anchorNode) || bar(sel.focusNode)) return setAt(null)
      const text = sel.toString().trim()
      if (!text) return setAt(null)
      const r = sel.getRangeAt(0).getBoundingClientRect()
      setAt({ x: r.left + r.width / 2, y: r.top, quote: { message_id: Number(a.dataset.messageId), name: a.dataset.quote || '', text: text.slice(0, 1000) } })
    }
    const later = () => { clearTimeout(timer); timer = window.setTimeout(check, 150) }
    const hide = () => setAt(null)
    document.addEventListener('selectionchange', later)
    const el = root.current
    el?.addEventListener('scroll', hide, { passive: true })
    return () => { clearTimeout(timer); document.removeEventListener('selectionchange', later); el?.removeEventListener('scroll', hide) }
  }, [root])
  if (!at) return null
  return (
    <button className="quote-pop" style={{ left: at.x, top: at.y }} onMouseDown={e => e.preventDefault()}
      onClick={() => { quoteInto(where, at.quote); getSelection()?.removeAllRanges(); setAt(null) }}>{t('引用')}</button>
  )
}

// 跳到被引用的那条：正显示着就直接滚过去，不然按“去发信的对话”的办法往前翻着找
export function jumpTo(chatId: number, messageId: number) {
  const el = document.querySelector<HTMLElement>(`[data-message-id="${messageId}"]`)
  if (el) { el.scrollIntoView({ block: 'center', behavior: 'smooth' }); flash(el); return }
  openChatOrThread(chatId, messageId)
}

// 发出去的消息上面那一小块引用：谁说的、说了什么，点了跳回原消息
export function QuoteBlock({ q, chatId }: { q: Quote; chatId: number }) {
  return (
    <button className="msg-quote" title={t('跳到原消息')} onClick={() => jumpTo(chatId, q.message_id)}>
      <b>{q.name || t('你')}</b><span>{q.text}</span>
    </button>
  )
}

// 输入框上面的引用：能去掉
export function QuoteBar({ q, onClear }: { q: Quote; onClear: () => void }) {
  return (
    <div className="quote-bar">
      <div className="quote-bar-text"><b>{t('引用 {name}', { name: q.name || t('你') })}</b><span>{q.text}</span></div>
      <button className="quote-bar-x" onClick={onClear} title={t('不引用了')} aria-label={t('不引用了')}><Icon name="x" size={14} /></button>
    </div>
  )
}

// ---------- 朗读 ----------
// 浏览器自带的语音合成，不花钱。去掉代码和 Markdown 记号，按文字的语言挑声音；再点一下停下。不支持的设备不显示
const synth: SpeechSynthesis | null = typeof window !== 'undefined' && 'speechSynthesis' in window && typeof SpeechSynthesisUtterance !== 'undefined'
  ? window.speechSynthesis : null
export const canSpeak = !!synth

let speaking: number | null = null
const listeners = new Set<() => void>()
const setSpeaking = (id: number | null) => { speaking = id; listeners.forEach(f => f()) }
export const useSpeaking = () => useSyncExternalStore(f => { listeners.add(f); return () => { listeners.delete(f) } }, () => speaking)

// 要念的字：代码块、图片、网址、表格线、Markdown 记号、附件路径都去掉
export function speakable(md: string): string {
  return md
    .replace(/```[\s\S]*?(```|$)/g, ' ')
    .replace(/^\[附件\] .*$/gm, '')   // i18n-ignore：存在消息里的标记
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/https?:\/\/\S+/g, '')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/<[^>]+>/g, ' ')
    .replace(/^\s*\|?[\s:|-]+\|[\s:|-]*$/gm, '')
    .replace(/\|/g, ' ')
    .replace(/^\s{0,3}(#{1,6}|>|[-*+]|\d+[.)])\s+/gm, '')
    .replace(/[*_~#]+/g, '')
    .replace(/\s+/g, ' ')
    .trim()
}

// 按文字挑语言：有假名是日语，汉字多是中文，否则按界面语言（英文界面念英文）
function langOf(text: string) {
  if (/[぀-ヿ]/.test(text)) return 'ja'
  const han = (text.match(/[一-鿿]/g) || []).length   // i18n-ignore：认汉字的正则
  const latin = (text.match(/[a-zA-Z]/g) || []).length
  return han * 3 >= latin ? 'zh' : 'en'
}

// 一句一句地念：Chrome 里一段太长会念到一半没声
function pieces(text: string) {
  const out: string[] = []
  for (const s of text.match(/[^。！？!?.;；\n]+[。！？!?.;；]*/g) || [text]) {
    const last = out[out.length - 1]
    if (last && last.length + s.length < 160) out[out.length - 1] = last + s
    else out.push(s)
  }
  return out.filter(x => x.trim())
}

export function speak(id: number, md: string) {
  if (!synth) return
  synth.cancel()
  if (speaking === id) { setSpeaking(null); return }
  const text = speakable(md)
  if (!text) return
  const code = langOf(text)
  const voices = synth.getVoices()
  const want = code === 'zh' ? ['zh-cn', 'zh-hans', 'zh'] : code === 'ja' ? ['ja'] : ['en-us', 'en']
  const voice = want.map(w => voices.find(v => v.lang.toLowerCase().replace('_', '-').startsWith(w))).find(Boolean)
  const parts = pieces(text)
  setSpeaking(id)
  parts.forEach((p, i) => {
    const u = new SpeechSynthesisUtterance(p)
    u.lang = voice?.lang || (code === 'zh' ? 'zh-CN' : code === 'ja' ? 'ja-JP' : 'en-US')
    if (voice) u.voice = voice
    if (i === parts.length - 1) u.onend = () => { if (speaking === id) setSpeaking(null) }
    u.onerror = () => { if (speaking === id && !synth.speaking) setSpeaking(null) }
    synth.speak(u)
  })
}
// 换页面、关窗口时别接着念
if (synth) window.addEventListener('pagehide', () => synth.cancel())

// ---------- “⋯”菜单 ----------
export type MenuItem = { label: string; run: () => void; hidden?: boolean }

// 消息下面不常用的操作收在这里。菜单往上开（消息多在屏幕下半），太靠上时往下开
export function MoreMenu({ items }: { items: MenuItem[] }) {
  const [open, setOpen] = useState(false)
  const [down, setDown] = useState(false)
  const box = useRef<HTMLSpanElement>(null)
  const list = items.filter(x => !x.hidden)
  useLayoutEffect(() => {
    if (open && box.current) setDown(box.current.getBoundingClientRect().top < 220)
  }, [open])
  useEffect(() => {
    if (!open) return
    const away = (e: PointerEvent) => { if (!box.current?.contains(e.target as Node)) setOpen(false) }
    const esc = (e: KeyboardEvent) => { if (e.key === 'Escape') { e.preventDefault(); setOpen(false) } }
    window.addEventListener('pointerdown', away)
    window.addEventListener('keydown', esc)
    return () => { window.removeEventListener('pointerdown', away); window.removeEventListener('keydown', esc) }
  }, [open])
  if (!list.length) return null
  return (
    <span className="more-wrap" ref={box}>
      <button className={'ghost-btn more-btn' + (open ? ' on' : '')} title={t('更多')} aria-label={t('更多')} aria-expanded={open}
        onClick={() => setOpen(!open)}>⋯</button>
      {open && <div className={'menu msg-menu' + (down ? ' down' : '')} role="menu">
        {list.map(x => <button key={x.label} role="menuitem" onClick={() => { setOpen(false); x.run() }}>{x.label}</button>)}
      </div>}
    </span>
  )
}

// ---------- 做成技能 / 定时任务 ----------
// 从这一轮（含它派的任务的过程）起草，打开现成的技能编辑器 / 定时任务表单，你看过、改过才保存
export function useDraftFrom(m: Message) {
  const [busy, setBusy] = useState<'' | 'skill' | 'routine'>('')
  const run = async (kind: 'skill' | 'routine') => {
    if (busy) return
    setBusy(kind)
    try {
      const r = await api(`/api/messages/${m.id}/draft`, { method: 'POST', body: { kind } })
      if (kind === 'skill') setTeachDraft({ bot_id: r.bot_id, draft: r.draft, steps: [], from: 'reply' })
      else setRoutineDraft({ bot_id: r.bot_id, routine: r.draft })
    } catch (e: any) { notice(e.message) }
    setBusy('')
  }
  return { busy, run }
}
