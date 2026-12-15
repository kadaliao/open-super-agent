// 主动找你的两件事（docs/plans/crewbase.md 的 proactive）：
// - 看板卡片的到期和提醒：卡片上的到期标记、卡片页里改时间、对话里到点的提醒卡（完成 / 开始做 / 过会儿提醒）；
// - 每日简报：主 Bot 右栏“定时”里的开关，对话里的简报卡（开头几句 + 每一项点了去看）。
// 对话里的两种卡用 registerCard 登记（meta.kind 是 reminder、brief），Chat.tsx 只 import 这个文件。
import { useEffect, useRef, useState } from 'react'
import { api, openChat, openNeed } from '../store'
import { lang, locale, t, tc } from '../i18n'
import { Icon } from '../icons'
import BotAvatar from './BotAvatar'
import Markdown from './Markdown'
import { registerCard } from '../cards'
import { fetchNeed, needAction, onBoard, openTask, patchNeed, snoozeNeed } from '../board'
import type { Need, Snooze } from '../board'
import type { Bot, Message, Routine } from '../types'
import { Runs, STATUS, when as whenFull } from './Routines'
import '../proactive.css'

// ---------- 时间 ----------
const pad = (n: number) => String(n).padStart(2, '0')
const hm = (d: Date) => d.toLocaleTimeString(locale, { hour: '2-digit', minute: '2-digit', hour12: lang === 'en' ? undefined : false })
const dayKey = (d: Date) => `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`

// 今天 10:00、明天 09:00、昨天 18:00，别的日子 12/20 10:00（英文 Dec 20, 10:00 AM）
export function whenShort(ts: number) {
  const d = new Date(ts * 1000), now = new Date()
  const off = (n: number) => { const x = new Date(now); x.setDate(x.getDate() + n); return dayKey(x) }
  const k = dayKey(d)
  if (k === off(0)) return t('今天 {time}', { time: hm(d) })
  if (k === off(1)) return t('明天 {time}', { time: hm(d) })
  if (k === off(-1)) return t('昨天 {time}', { time: hm(d) })
  return d.toLocaleString(locale, lang === 'en'
    ? { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit', ...(d.getFullYear() !== now.getFullYear() ? { year: 'numeric' } : {}) }
    : { ...(d.getFullYear() !== now.getFullYear() ? { year: 'numeric' } : {}), month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hour12: false })
}

// <input type="datetime-local"> 的值和秒数互转（都是浏览器这边的本地时间）
const toInput = (ts: number | null | undefined) => {
  if (!ts) return ''
  const d = new Date(ts * 1000)
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`
}
const fromInput = (v: string) => v ? Math.floor(new Date(v).getTime() / 1000) : null
const ended = (n: Pick<Need, 'column'>) => n.column === 'done' || n.column === 'cancelled'
const isToday = (ts: number) => dayKey(new Date(ts * 1000)) === dayKey(new Date())

// ---------- 看板卡片上的到期标记 ----------
// 有到期时间：过期的红色，今天到期的橙色；只有提醒时间：小铃铛。做完、取消的不显示提醒
export function DueTag({ n }: { n: Need }) {
  if (n.due) {
    const tone = ended(n) ? '' : n.overdue ? ' bad' : isToday(n.due) ? ' warn' : ''
    return <span className={'tag pa-due' + tone} title={n.overdue ? t('已经过了到期时间') : t('到期时间')}>
      <Icon name="clock" size={12} />{n.overdue ? t('过期 · {when}', { when: whenShort(n.due) }) : whenShort(n.due)}
    </span>
  }
  if (n.remind && !ended(n)) return <span className="tag pa-due" title={t('到点会在对话里提醒你')}><Icon name="bell" size={12} />{whenShort(n.remind)}</span>
  return null
}

// ---------- 卡片页里的到期、提醒 ----------
// 改完失焦（手机上是选完）才存；“去掉”清空。过去的时间服务端会说
function TimeField({ label, value, disabled, onSave }: { label: string; value: number | null | undefined; disabled: boolean; onSave: (ts: number | null) => void }) {
  const [v, setV] = useState(toInput(value))
  useEffect(() => setV(toInput(value)), [value])
  const commit = () => { const ts = fromInput(v); if (ts !== (value ?? null)) onSave(ts) }
  return (
    <label className="bd-meta-item pa-time">{label}
      <input type="datetime-local" value={v} disabled={disabled} onChange={e => setV(e.target.value)} onBlur={commit}
        onKeyDown={e => { if (e.key === 'Enter') commit() }} />
      {value ? <button className="link-btn small" disabled={disabled} onClick={e => { e.preventDefault(); setV(''); onSave(null) }}>{t('去掉')}</button> : null}
    </label>
  )
}

export function NeedTimes({ n, disabled, run }: { n: Need; disabled: boolean; run: (f: () => Promise<Need>) => void }) {
  if (n.due === undefined) return null   // 旧版服务没有到期和提醒
  const off = disabled || ended(n)
  return <>
    <TimeField label={t('到期')} value={n.due} disabled={off} onSave={ts => run(() => patchNeed(n.id, { due: ts }))} />
    <TimeField label={t('提醒')} value={n.remind} disabled={off} onSave={ts => run(() => patchNeed(n.id, { remind: ts }))} />
    {n.overdue && <span className="tag bad">{t('已过期')}</span>}
  </>
}

// 新建卡片里的两个可选时间
export function NewNeedTimes({ due, remind, setDue, setRemind }: { due: string; remind: string; setDue: (v: string) => void; setRemind: (v: string) => void }) {
  return (
    <div className="bd-new-row">
      <label className="field">{t('到期（可选）')}<input type="datetime-local" value={due} onChange={e => setDue(e.target.value)} /></label>
      <label className="field">{t('提醒（可选，到点在对话里叫你）')}<input type="datetime-local" value={remind} onChange={e => setRemind(e.target.value)} /></label>
    </div>
  )
}
export const timesBody = (due: string, remind: string) => ({ ...(due ? { due: fromInput(due) } : {}), ...(remind ? { remind: fromInput(remind) } : {}) })

// 看板的“今天到期 / 过期”筛选
export function DueFilter({ due, setDue }: { due: 'today' | 'overdue' | null; setDue: (v: 'today' | 'overdue' | null) => void }) {
  const opts: ['today' | 'overdue' | null, string][] = [[null, t('不限')], ['today', t('今天到期')], ['overdue', t('过期')]]
  return (
    <div className="pills" role="group" aria-label={t('到期')}>
      <span className="pills-label">{t('到期')}</span>
      {opts.map(([v, label]) => <button key={label} aria-pressed={due === v} className={due === v ? 'on' : ''} onClick={() => setDue(v)}>{label}</button>)}
    </div>
  )
}

// ---------- 对话里的提醒卡 ----------
type Ref = { id: number; key?: string | null; title: string; due?: number | null; remind?: number | null; alarm?: number }

// 卡的最新状态：先取一次，卡变了再取（删了的是 null）
function useLive(ids: number[]) {
  const [live, setLive] = useState<Record<number, Need | null>>({})
  const key = ids.join(',')
  useEffect(() => {
    const get = (id: number) => fetchNeed(id).then(n => setLive(s => ({ ...s, [id]: n }))).catch(() => setLive(s => ({ ...s, [id]: null })))
    ids.forEach(get)
    return onBoard(nid => { if (nid === null) ids.forEach(get); else if (ids.includes(nid)) get(nid) })
  }, [key])
  return [live, (n: Need) => setLive(s => ({ ...s, [n.id]: { ...s[n.id], ...n } as Need }))] as const
}

function ReminderRow({ r, n, onChanged }: { r: Ref; n: Need | null | undefined; onChanged: (n: Need) => void }) {
  const [busy, setBusy] = useState(false)
  const [later, setLater] = useState(false)
  const [err, setErr] = useState('')
  const act = async (f: () => Promise<Need>) => {
    setBusy(true); setErr('')
    try { onChanged(await f()); setLater(false) } catch (e: any) { setErr(e.message) }
    setBusy(false)
  }
  const gone = n === null
  const done = n && ended(n), archived = !!n?.archived
  const moved = n && !done && n.remind && r.alarm && n.remind > r.alarm + 30 ? n.remind : null   // 已经改到以后再提醒
  const LATER: [Snooze, string][] = [['1h', t('1 小时后')], ['tomorrow', t('明天 9 点')], ['week', t('下周一 9 点')]]
  return (
    <div className={'pa-row' + (done || gone ? ' over' : '')}>
      <button className="pa-title" onClick={() => !gone && openNeed(r.id)} disabled={gone} title={gone ? t('这张卡已经删除') : t('打开卡片')}>
        {(n?.key ?? r.key) && <b className="bd-key">{n?.key ?? r.key}</b>}<span>{n?.title ?? r.title}</span>
      </button>
      <div className="pa-when muted small">
        {n?.due ?? r.due ? <span>{t('到期 {when}', { when: whenShort((n?.due ?? r.due)!) })}</span> : null}
        {moved && <span>{t('改到 {when} 再提醒', { when: whenShort(moved) })}</span>}
        {gone ? <span>{t('卡已删除')}</span> : done ? <span className="tag good">{n!.column === 'done' ? t('已完成') : t('已取消')}</span>
          : archived ? <span>{t('已归档')}</span> : n && n.column !== 'todo' && <span className="tag info">{n.column === 'waiting' ? t('等你处理') : t('进行中')}</span>}
      </div>
      {n && !done && !archived && <div className="pa-actions">
        <button className="btn small" disabled={busy} onClick={() => act(() => needAction(r.id, 'done'))}><Icon name="check" size={14} className="lead" />{t('完成')}</button>
        {n.column === 'todo' && <button className="btn small" disabled={busy} onClick={() => act(() => needAction(r.id, 'start'))}><Icon name="play" size={14} className="lead" />{t('开始做')}</button>}
        <button className={'btn small' + (later ? ' on' : '')} disabled={busy} aria-expanded={later} onClick={() => setLater(!later)}><Icon name="clock" size={14} className="lead" />{t('过会儿提醒')}</button>
        {later && <div className="pa-later" role="group" aria-label={t('过会儿提醒')}>
          {LATER.map(([f, label]) => <button key={f} className="btn small" disabled={busy} onClick={() => act(() => snoozeNeed(r.id, f))}>{label}</button>)}
        </div>}
      </div>}
      {err && <div className="error-line">{err}</div>}
    </div>
  )
}

function ReminderCard({ m, bot, showName }: { m: Message; bot?: Bot; showName: boolean }) {
  const refs: Ref[] = m.meta.needs || []
  const [live, update] = useLive(refs.map(r => r.id))
  const late = m.content.match(/（本该 .+? 提醒，那时服务没开着）/)   // i18n-ignore：服务端写在消息里的说明，只用来判断有没有
  return (
    <div className="msg bot">
      {bot && <BotAvatar avatar={bot.avatar} size={28} />}
      <div className="msg-body">
        {showName && <div className="speaker">{bot?.name || t('已删除的 Bot')}</div>}
        <div className="pa-card">
          <div className="pa-head"><Icon name="bell" size={16} /><b>{refs.length > 1 ? t('到点的卡（{n} 张）', { n: refs.length }) : t('提醒')}</b>
            <span className="muted small">{new Date(m.ts * 1000).toLocaleTimeString(locale, { hour: '2-digit', minute: '2-digit' })}</span></div>
          {late && <div className="muted small">{t('服务没开着的时候到的点，开起来以后补发的。')}</div>}
          {refs.map(r => <ReminderRow key={r.id} r={r} n={live[r.id]} onChanged={update} />)}
        </div>
      </div>
    </div>
  )
}

// ---------- 对话里的每日简报 ----------
type Item = { kind: string; id: number; title: string; key?: string; bot_id?: number; chat_id?: number; at?: number; all_day?: boolean }
type BriefData = {
  date: string; waiting: Item[]; overdue: Item[]; due_today: Item[]; done: Item[]; failed: Item[]; routines: Item[]; events: Item[]
  counts: Record<string, number>; cost: number; calls: number; currency: string
}

function go(it: Item) {
  if (it.kind === 'need') return openNeed(it.id)
  if (it.kind === 'task') return openTask(it.id, it.bot_id, it.chat_id)
  if (it.kind === 'routine') return window.dispatchEvent(new CustomEvent('osa-open-bot', { detail: { botId: it.bot_id, tab: 'routines' } }))
  if (it.chat_id) return openChat(it.chat_id)   // 确认、提问、请你接手：去那个对话里处理
}

function itemWhen(sec: string, it: Item) {
  if (sec === 'events') return it.all_day ? t('全天') : it.at ? hm(new Date(it.at * 1000)) : ''
  if (!it.at) return ''
  return sec === 'overdue' || sec === 'due_today' ? whenShort(it.at) : hm(new Date(it.at * 1000))
}

function BriefCard({ m, bot, showName }: { m: Message; bot?: Bot; showName: boolean }) {
  const b: BriefData | undefined = m.meta.brief
  if (!b) return <BriefFallback m={m} bot={bot} showName={showName} />
  const secs: [keyof BriefData, string, string][] = [
    ['waiting', t('等你处理'), 'warn'], ['overdue', t('已经过期的卡'), 'bad'], ['due_today', t('今天到期的卡'), 'warn'], ['events', t('今天的日程'), ''],
    ['failed', t('过去一天没做完的'), 'bad'], ['done', t('过去一天做完的'), 'good'], ['routines', t('今天还要跑的定时任务'), ''],
  ]
  return (
    <div className="msg bot">
      {bot && <BotAvatar avatar={bot.avatar} size={28} />}
      <div className="msg-body">
        {showName && <div className="speaker">{bot?.name || t('已删除的 Bot')}</div>}
        <div className="pa-card pa-brief">
          <div className="pa-head"><Icon name="sun" size={16} /><b>{t('每日简报')}</b><span className="muted small">{b.date}</span></div>
          {m.meta.intro && <p className="pa-intro">{m.meta.intro}</p>}
          {secs.map(([k, head, tone]) => {
            const items = b[k] as Item[]
            if (!items?.length) return null
            const n = b.counts?.[k as string] ?? items.length
            return (
              <div key={k} className="pa-sec">
                <h5 className={tone}>{head}<span className="pa-n">{n}</span></h5>
                {items.map((it, i) => {
                  const w = itemWhen(k as string, it)
                  const can = it.kind !== 'event'
                  return (
                    <button key={i} className={'pa-item' + (can ? '' : ' static')} disabled={!can} onClick={() => go(it)}>
                      {it.key && <b className="bd-key">{it.key}</b>}<span className="pa-item-t">{it.title}</span>
                      {w && <span className="pa-item-w">{w}</span>}
                    </button>
                  )
                })}
                {n > items.length && <div className="muted small pa-more">{t('还有 {n} 条', { n: n - items.length })}</div>}
              </div>
            )
          })}
          {b.calls > 0 && <div className="muted small">{t('昨天花了 {cost}（{n} 次模型调用）', { cost: `${b.currency}${b.cost.toFixed(2)}`, n: b.calls })}</div>}
        </div>
      </div>
    </div>
  )
}

function BriefFallback({ m, bot, showName }: { m: Message; bot?: Bot; showName: boolean }) {
  return (
    <div className="msg bot">
      {bot && <BotAvatar avatar={bot.avatar} size={28} />}
      <div className="msg-body">
        {showName && <div className="speaker">{bot?.name || t('已删除的 Bot')}</div>}
        <Markdown text={m.content} />
      </div>
    </div>
  )
}

registerCard('reminder', ({ m, bot, group }) => <ReminderCard key={m.id} m={m} bot={bot} showName={group} />)
registerCard('brief', ({ m, bot, group }) => <BriefCard key={m.id} m={m} bot={bot} showName={group} />)

// ---------- 主 Bot 右栏“定时”里的每日简报 ----------
type BriefState = { enabled: boolean; time: string; days: number[]; quiet: boolean; id: number | null; bot_id: number | null
  next_run: number | null; running: boolean; last_run: Routine['last_run'] }
const DAYS = [tc('weekday', '一'), tc('weekday', '二'), tc('weekday', '三'), tc('weekday', '四'), tc('weekday', '五'), tc('weekday', '六'), tc('weekday', '日')]

export function BriefBlock({ bot }: { bot: Bot }) {
  const [s, setS] = useState<BriefState | null>(null)
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  const [runs, setRuns] = useState(false)
  const [time, setTime] = useState('')
  const alive = useRef(true)
  const load = () => api<BriefState>('/api/brief').then(x => { if (alive.current) { setS(x); setTime(x.time) } }).catch(() => {})
  useEffect(() => {
    alive.current = true
    load()
    window.addEventListener('osa-routines', load)
    return () => { alive.current = false; window.removeEventListener('osa-routines', load) }
  }, [bot.id])
  if (!s) return null
  const save = async (body: Partial<BriefState>) => {
    setBusy(true); setErr('')
    try { const x = await api<BriefState>('/api/brief', { method: 'PUT', body }); setS(x); setTime(x.time) } catch (e: any) { setErr(e.message) }
    setBusy(false)
  }
  const now = async () => {
    setBusy(true); setErr('')
    try { await api('/api/brief/run', { method: 'POST' }); load() } catch (e: any) { setErr(e.message) }
    setBusy(false)
  }
  const toggleDay = (d: number) => save({ days: s.days.includes(d) ? s.days.filter(x => x !== d) : [...s.days, d].sort() })
  return (
    <div className={'routine pa-brief-set' + (s.enabled ? '' : ' off')}>
      <div className="pa-brief-top">
        <span><b>{t('每日简报')}</b><span className="muted small">{t('每天按时在这里发一份：等你处理的、今天到期的卡、昨天做完和没做完的、今天的日程和花费。')}</span></span>
        <label className="switch" title={s.enabled ? t('关掉') : t('打开')}>
          <input type="checkbox" checked={s.enabled} disabled={busy} onChange={e => save({ enabled: e.target.checked })} /><span />
        </label>
      </div>
      {s.enabled && <>
        <div className="pa-brief-row">
          <label className="pa-brief-time">{t('时间')}<input type="time" value={time} disabled={busy} onChange={e => setTime(e.target.value)} onBlur={() => time && time !== s.time && save({ time })} /></label>
          <div className="day-row">
            {DAYS.map((d, i) => <button key={d} className={s.days.includes(i + 1) ? 'on' : ''} disabled={busy} onClick={() => toggleDay(i + 1)}>{d.slice(0, 2)}</button>)}
            <span className="muted small">{s.days.length ? '' : t('不选 = 每天')}</span>
          </div>
        </div>
        <label className="check"><input type="checkbox" checked={s.quiet} disabled={busy} onChange={e => save({ quiet: e.target.checked })} />{t('没什么要说的就不发')}</label>
      </>}
      <div className="muted small">
        {s.enabled && s.next_run ? t('下次 {when}', { when: whenFull(s.next_run) }) : ''}
        {s.running ? (s.enabled && s.next_run ? ' · ' : '') + t('正在写') : ''}
        {s.last_run && <>{(s.enabled && s.next_run) || s.running ? ' · ' : ''}{t('上次 {when} {status}', { when: whenFull(s.last_run.ts), status: STATUS[s.last_run.status] || s.last_run.status })}</>}
      </div>
      {err && <div className="error-line">{err}</div>}
      <div className="app-actions">
        <button className="btn" disabled={busy || s.running} onClick={now}>{t('现在来一份')}</button>
        {s.id && <button className="btn" onClick={() => setRuns(!runs)}>{t('记录')}</button>}
      </div>
      {runs && s.id && <Runs id={s.id} />}
    </div>
  )
}
