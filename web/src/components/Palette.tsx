import { useEffect, useMemo, useRef, useState } from 'react'
import type { KeyboardEvent, ReactNode } from 'react'
import { api, openChat, openChatOrThread, openLibrary, openNeed, useStore } from '../store'
import { locale, t } from '../i18n'
import { Icon } from '../icons'
import { isEnter } from '../keys'
import BotAvatar from './BotAvatar'
import { GroupFace } from './Chat'
import { GROUPS } from './Settings'
import './Palette.css'

// ⌘K / Ctrl+K 的搜索面板：一个框搜对话里的消息（含讨论串、群聊）、发过的文件内容、资料库页面、需求卡、Bot 和群、设置页。
// 消息、文件、页面、卡由服务端 /api/search/all 找（只按词，不算向量）；Bot、群、设置页在本地按名字找。
// 别处打开它：window.dispatchEvent(new Event('osa-palette'))（手机上侧栏顶上的搜索按钮）

type Place = { kind: 'direct' | 'group' | 'thread' | 'gone'; title: string; bot_id?: number | null; parent?: number; parent_kind?: string }
type Hit = { id: number; chat_id: number; place: Place; bot_id: number | null; role: string; ts: number; snippet: string; match: 'text' | 'file'; file?: { name: string; doc?: string; path?: string } }
type PageHit = { ref: number; title: string; snippet: string }
type Card = { id: number; key: string; title: string; snippet: string }
type Result = { messages: Hit[]; files: Hit[]; pages: PageHit[]; cards: Card[]; pending: number }
const FEW = 6
type Item = { key: string; group: string; icon: ReactNode; title: ReactNode; sub?: ReactNode; meta?: string; go: () => void }

const when = (ts: number) => {
  const d = new Date(ts * 1000)
  const same = d.getFullYear() === new Date().getFullYear()
  return d.toLocaleDateString(locale, same ? { month: 'short', day: 'numeric' } : { year: 'numeric', month: 'short', day: 'numeric' })
}

// 摘要是消息原文的一截：去掉加粗、代码、标题的 Markdown 记号，读着顺
const bare = (x: string) => x.replace(/\*\*|`/g, '').replace(/(^|\s)#{1,6}\s/g, '$1')

// 把搜的词在结果里标出来：按空格分开的每个词，不分大小写
function Mark({ text, q }: { text: string; q: string }) {
  const words = q.trim().split(/\s+/).filter(Boolean).map(w => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
  if (!words.length) return <>{text}</>
  const parts = text.split(new RegExp(`(${words.join('|')})`, 'gi'))
  return <>{parts.map((p, i) => i % 2 ? <mark key={i}>{p}</mark> : p)}</>
}

export function usePaletteKey(open: () => void) {
  useEffect(() => {
    const h = (e: globalThis.KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === 'k' && !e.isComposing) { e.preventDefault(); open() }
    }
    const ev = () => open()
    window.addEventListener('keydown', h)
    window.addEventListener('osa-palette', ev)
    return () => { window.removeEventListener('keydown', h); window.removeEventListener('osa-palette', ev) }
  }, [open])
}

export default function Palette({ onClose }: { onClose: () => void }) {
  const bots = useStore(s => s.bots)
  const chats = useStore(s => s.chats)
  const [q, setQ] = useState('')
  const [bot, setBot] = useState(0)
  const [res, setRes] = useState<Result | null>(null)
  const [busy, setBusy] = useState(false)
  const [sel, setSel] = useState(0)
  const [more, setMore] = useState(false)   // 消息先只列几条，别把页面、卡、设置挤到下面去
  useEffect(() => setMore(false), [q, bot])
  const list = useRef<HTMLDivElement>(null)
  const input = useRef<HTMLInputElement>(null)
  useEffect(() => { input.current?.focus() }, [])

  useEffect(() => {
    const text = q.trim()
    if (!text) { setRes(null); setBusy(false); return }
    setBusy(true)
    let live = true
    const timer = setTimeout(() => api<Result>(`/api/search/all?q=${encodeURIComponent(text)}${bot ? `&bot_id=${bot}` : ''}`)
      .then(r => { if (live) setRes(r) }).catch(() => { if (live) setRes({ messages: [], files: [], pages: [], cards: [], pending: 0 }) })
      .finally(() => { if (live) setBusy(false) }), 200)
    return () => { live = false; clearTimeout(timer) }
  }, [q, bot])

  const items = useMemo(() => {
    const text = q.trim().toLowerCase()
    if (!text) return []
    const out: Item[] = []
    const close = (f: () => void) => () => { onClose(); f() }
    const face = (h: Hit) => {
      const p = h.place
      if (p.kind === 'group' || p.parent_kind === 'group') {
        const c = chats.find(x => x.id === (p.kind === 'group' ? h.chat_id : p.parent))
        return <GroupFace image={c?.image} bots={(c?.bot_ids || []).map(i => bots.find(b => b.id === i)).filter((b): b is NonNullable<typeof b> => !!b)} size={24} stack={16} />
      }
      const b = bots.find(x => x.id === p.bot_id)
      return b ? <BotAvatar avatar={b.avatar} size={24} /> : <Icon name="message" size={16} />
    }
    const where = (h: Hit) => {
      const name = h.place.title || t('已删除的对话')
      const who = h.role === 'user' ? t('你') : h.role === 'assistant' ? (bots.find(b => b.id === h.bot_id)?.name || 'Bot') : t('任务')
      return `${h.place.kind === 'thread' ? t('{name} · 讨论串', { name }) : name} · ${who}`
    }
    // Bot 和群：按名字
    for (const b of bots) {
      if (!b.name.toLowerCase().includes(text) || (bot && b.id !== bot)) continue
      out.push({ key: `b${b.id}`, group: t('Bot 和群'), icon: <BotAvatar avatar={b.avatar} size={24} />, title: <Mark text={b.name} q={q} />, sub: t('打开和它的对话'), go: close(() => openChat(b.chat_id)) })
    }
    for (const c of chats) {
      if (c.kind !== 'group' || !c.title.toLowerCase().includes(text) || (bot && !c.bot_ids.includes(bot))) continue
      const members = c.bot_ids.map(i => bots.find(b => b.id === i)).filter((b): b is NonNullable<typeof b> => !!b)
      out.push({ key: `g${c.id}`, group: t('Bot 和群'), icon: <GroupFace image={c.image} bots={members} size={24} stack={16} />, title: <Mark text={c.title} q={q} />, sub: t('群聊 · {n} 个 Bot', { n: members.length }), go: close(() => openChat(c.id)) })
    }
    const msgs = res?.messages || []
    for (const h of more ? msgs : msgs.slice(0, FEW)) {
      out.push({ key: `m${h.id}`, group: t('消息'), icon: face(h), title: <Mark text={bare(h.snippet)} q={q} />, sub: where(h), meta: when(h.ts), go: close(() => openChatOrThread(h.chat_id, h.id)) })
    }
    if (!more && msgs.length > FEW) {
      out.push({ key: 'more', group: t('消息'), icon: <Icon name="chevron" size={16} />, title: t('再看 {n} 条消息', { n: msgs.length - FEW }), go: () => setMore(true) })
    }
    for (const h of res?.files || []) {
      out.push({ key: `f${h.id}`, group: t('文件'), icon: <Icon name="file" size={16} />, title: h.file?.name || t('文件'), sub: <><Mark text={h.snippet} q={q} /><span className="pal-where"> · {where(h)}</span></>, meta: when(h.ts), go: close(() => openChatOrThread(h.chat_id, h.id)) })
    }
    if (!bot) for (const p of res?.pages || []) {
      out.push({ key: `p${p.ref}`, group: t('资料库'), icon: <Icon name="library" size={16} />, title: <Mark text={p.title || t('无标题')} q={q} />, sub: <Mark text={p.snippet} q={q} />, go: close(() => openLibrary(p.ref)) })
    }
    for (const c of res?.cards || []) {
      out.push({ key: `c${c.id}`, group: t('需求'), icon: <Icon name="kanban" size={16} />, title: <><span className="pal-key">{c.key}</span><Mark text={c.title} q={q} /></>, sub: c.snippet ? <Mark text={c.snippet} q={q} /> : undefined, go: close(() => openNeed(c.id)) })
    }
    if (!bot) for (const g of GROUPS) for (const [k, name, icon] of g.items) {
      if (!name.toLowerCase().includes(text) && !g.name.toLowerCase().includes(text)) continue
      out.push({ key: `s${k}`, group: t('设置'), icon: <Icon name={icon} size={16} />, title: <Mark text={name} q={q} />, sub: g.name, go: close(() => window.dispatchEvent(new CustomEvent('osa-open-settings', { detail: k }))) })
    }
    return out
  }, [q, res, bots, chats, bot, more, onClose])

  useEffect(() => { if (!more) setSel(0) }, [items, more])
  useEffect(() => { list.current?.querySelector('.pal-item.on')?.scrollIntoView({ block: 'nearest' }) }, [sel])

  const onKey = (e: KeyboardEvent) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return   // 输入法还在拼字：方向键、回车、Esc 都是给输入法的
    if (e.key === 'Escape') { e.preventDefault(); onClose() }
    else if (e.key === 'ArrowDown' || (e.ctrlKey && e.key === 'n')) { e.preventDefault(); setSel(s => Math.min(s + 1, items.length - 1)) }
    else if (e.key === 'ArrowUp' || (e.ctrlKey && e.key === 'p')) { e.preventDefault(); setSel(s => Math.max(s - 1, 0)) }
    else if (isEnter(e)) { e.preventDefault(); items[sel]?.go() }
  }

  const empty = q.trim() && !busy && res && !items.length
  let last = ''
  return (
    <div className="modal-bg pal-bg" onMouseDown={e => { if (e.target === e.currentTarget) onClose() }}>
      <div className="modal pal" role="dialog" aria-label={t('搜索')} onKeyDown={onKey}>
        <div className="pal-head">
          <Icon name="search" size={18} className="pal-glass" />
          <input ref={input} className="pal-input" value={q} onChange={e => setQ(e.target.value)} placeholder={t('搜索消息、文件、页面、需求、Bot、设置…')}
                 aria-label={t('搜索')} enterKeyHint="search" autoComplete="off" spellCheck={false} />
          <select className="pal-bot" value={bot} onChange={e => setBot(Number(e.target.value))} aria-label={t('按 Bot 筛')}>
            <option value={0}>{t('所有 Bot')}</option>
            {bots.map(b => <option key={b.id} value={b.id}>{b.name}</option>)}
          </select>
          <button className="icon-btn pal-close" onClick={onClose} title={t('关闭')} aria-label={t('关闭')}><Icon name="x" size={16} /></button>
        </div>
        <div className="pal-list" ref={list}>
          {!q.trim() && <div className="pal-hint">{t('搜所有对话里说过的话、发过的文件里的字，也能跳到页面、需求卡、Bot 和设置。')}</div>}
          {items.map((it, i) => {
            const head = it.group !== last ? <div className="pal-group" key={'h' + it.group}>{it.group}</div> : null
            last = it.group
            return [head, (
              <button key={it.key} className={'pal-item' + (i === sel ? ' on' : '')} onMouseMove={() => sel !== i && setSel(i)} onClick={it.go}>
                <span className="pal-icon">{it.icon}</span>
                <span className="pal-text">
                  <span className="pal-title">{it.title}</span>
                  {it.sub && <span className="pal-sub">{it.sub}</span>}
                </span>
                {it.meta && <span className="pal-meta">{it.meta}</span>}
              </button>
            )]
          })}
          {empty && <div className="pal-hint">{t('没找到“{q}”', { q: q.trim() })}</div>}
          {busy && !items.length && <div className="pal-hint">{t('搜索中…')}</div>}
          {!!res?.pending && <div className="pal-hint small">{t('还在整理以前的消息（剩 {n} 条），结果可能不全', { n: res.pending })}</div>}
        </div>
        <div className="pal-foot">
          <span><kbd>↑</kbd><kbd>↓</kbd> {t('选择')}</span><span><kbd>↵</kbd> {t('打开')}</span><span><kbd>Esc</kbd> {t('关闭')}</span>
        </div>
      </div>
    </div>
  )
}
