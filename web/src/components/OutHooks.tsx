import { useEffect, useRef, useState } from 'react'
import { api } from '../store'
import { Icon } from '../icons'
import { locale, t } from '../i18n'
import { ask } from './Dialog'
import { useToast } from './settingsKit'
import '../net.css'

// 设置 → 对外通知：这里发生的事 POST 到你填的网址（outhooks.rs）
type Hook = {
  id: number; name: string; url: string; events: string[]; private: boolean; enabled: boolean
  last: { status: string; code: number | null; error: string; time: number; event: string } | null
}
type Delivery = { id: string; event: string; status: string; attempts: number; next_at: number | null; code: number | null; error: string; created: number; updated: number; body: any }
type List = { hooks: Hook[]; events: string[]; locked: boolean; private_ok: boolean }

const EVENT_NAMES: Record<string, string> = {
  'task.done': t('任务做完'), 'task.failed': t('任务失败'), 'approval.pending': t('等你处理（确认、提问、接手）'),
  'approval.resolved': t('等你处理的事已处理'), 'routine.finished': t('定时任务和事件跑完'), 'card.done': t('看板的卡完成'), ping: t('测试'),
}
const STATUS: Record<string, [string, string]> = {
  ok: [t('已送达'), 'ok'], failed: [t('没送到'), 'bad'], retrying: [t('稍后重试'), ''], pending: [t('等待发送'), ''],
}
const when = (ts: number) => new Date(ts * 1000).toLocaleString(locale, { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' })

export default function OutHooks() {
  const toast = useToast()
  const [d, setD] = useState<List | null>(null)
  const [adding, setAdding] = useState(false)
  const [secret, setSecret] = useState<{ name: string; value: string } | null>(null)
  const load = () => api<List>('/api/outhooks').then(setD).catch(e => toast(e.message, true))
  useEffect(() => { load() }, [])
  if (!d) return <p className="muted small">{t('加载中…')}</p>
  return <div>
    <p className="muted">{t('任务做完、失败、等你确认这些事发生时，往你填的网址发一条 JSON（POST），可以接到 n8n、Zapier、自己的程序或别的通知服务。每条都带签名，对方能验证确实是这里发的。')}</p>
    {d.locked && <p className="muted small">{t('演示模式下不能设置对外通知。')}</p>}
    {secret && <SecretBox name={secret.name} value={secret.value} onClose={() => setSecret(null)} />}
    {d.hooks.map(h => <HookCard key={h.id} h={h} all={d.events} ro={d.locked} privateOk={d.private_ok} onChange={load} />)}
    {!d.hooks.length && !adding && <p className="muted small">{t('还没有对外通知')}</p>}
    {!d.locked && (adding
      ? <HookForm all={d.events} privateOk={d.private_ok} onCancel={() => setAdding(false)}
          onSaved={(r) => { setAdding(false); if (r.secret) setSecret({ name: r.hook.name, value: r.secret }); load() }} />
      : <button className="btn" onClick={() => setAdding(true)}><Icon name="plus" size={14} />{t('添加对外通知')}</button>)}
    <details className="oh-help">
      <summary>{t('对方收到的是什么')}</summary>
      <pre className="m-copy">{`POST <url>
Content-Type: application/json
X-OSA-Event: task.done
X-OSA-Delivery: 3f1c…（${t('重发时不变，用来去重')}）
X-OSA-Signature-256: t=1765800000,v1=<hex>

{"id": "3f1c…", "event": "task.done", "time": "2026-12-15T08:00:00Z", "data": {…}}`}</pre>
      <p className="muted small">{t('验证签名：用密钥对“t 的值 + 英文句点 + 原始请求体”算 HMAC-SHA256，和 v1 比；t 离现在太久的不要认。对方回 2xx 算送到；没送到的按 30 秒、1 分钟、2 分钟……往后推着重试，最多 8 次；4xx（408、429 除外）不重试。')}</p>
    </details>
  </div>
}

function SecretBox({ name, value, onClose }: { name: string; value: string; onClose: () => void }) {
  const ref = useRef<HTMLInputElement>(null)
  const [copied, setCopied] = useState(false)
  const copy = () => {
    ref.current?.select()
    const ok = navigator.clipboard ? navigator.clipboard.writeText(value) : Promise.resolve(document.execCommand('copy'))
    ok.then(() => setCopied(true), () => {})
  }
  return <div className="ch-card oh-secret">
    <b>{t('「{name}」的签名密钥', { name })}</b>
    <p className="muted small">{t('只显示这一次，关掉就看不到了。填到接收方用来验证签名。')}</p>
    <span className="env-row"><input ref={ref} readOnly value={value} onFocus={e => e.target.select()} />
      <button className="btn" onClick={copy}>{copied ? t('已复制') : t('复制')}</button>
      <button className="btn" onClick={onClose}>{t('我存好了')}</button></span>
  </div>
}

function EventPicker({ all, value, onChange }: { all: string[]; value: string[]; onChange: (v: string[]) => void }) {
  return <div className="oh-events">
    {all.map(e => (
      <label key={e} className="check">
        <input type="checkbox" checked={value.includes(e)} onChange={x => onChange(x.target.checked ? [...value, e] : value.filter(v => v !== e))} />
        {EVENT_NAMES[e] || e}
      </label>))}
  </div>
}

function HookForm({ h, all, privateOk, onCancel, onSaved }: {
  h?: Hook; all: string[]; privateOk: boolean; onCancel: () => void; onSaved: (r: any) => void
}) {
  const [name, setName] = useState(h?.name || '')
  const [url, setUrl] = useState(h?.url || '')
  const [events, setEvents] = useState<string[]>(h?.events || all)
  const [priv, setPriv] = useState(!!h?.private)
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  const save = async () => {
    setErr(''); setBusy(true)
    try {
      const body = { name, url, events, private: priv }
      onSaved(h ? await api(`/api/outhooks/${h.id}`, { method: 'PUT', body }) : await api('/api/outhooks', { method: 'POST', body }))
    } catch (e: any) { setErr(e.message) }
    setBusy(false)
  }
  return <div className="ch-card oh-form">
    <label className="field">{t('网址')}
      <input value={url} onChange={e => setUrl(e.target.value)} placeholder="https://example.com/hooks/osa" spellCheck={false} autoCapitalize="off" />
    </label>
    <label className="field">{t('名字（可选）')}
      <input value={name} onChange={e => setName(e.target.value)} placeholder={t('比如 n8n')} />
    </label>
    <div className="field">{t('发哪些事')}<EventPicker all={all} value={events} onChange={setEvents} /></div>
    {(privateOk || priv) && <label className="check">
      <input type="checkbox" checked={priv} disabled={!privateOk} onChange={e => setPriv(e.target.checked)} />
      <span>{t('允许内网地址')} <span className="muted small">{t('接收方在本机或局域网里（比如 192.168.x.x、localhost）才勾')}</span></span>
    </label>}
    {err && <div className="error-line">{err}</div>}
    <div className="row-actions">
      <button className="btn primary" disabled={busy || !url.trim() || !events.length} onClick={save}>{h ? t('保存') : t('添加')}</button>
      <button className="btn" onClick={onCancel}>{t('取消')}</button>
    </div>
  </div>
}

function HookCard({ h, all, ro, privateOk, onChange }: { h: Hook; all: string[]; ro: boolean; privateOk: boolean; onChange: () => void }) {
  const toast = useToast()
  const [editing, setEditing] = useState(false)
  const [log, setLog] = useState<Delivery[] | null>(null)
  const [busy, setBusy] = useState(false)
  const loadLog = () => api(`/api/outhooks/${h.id}/deliveries`).then(r => setLog(r.deliveries))
  const act = async (fn: () => Promise<any>) => {
    try { await fn(); onChange(); if (log) loadLog() } catch (e: any) { toast(e.message, true) }
  }
  const test = async () => {
    setBusy(true)
    await act(async () => {
      const r = await api(`/api/outhooks/${h.id}/test`, { method: 'POST' })
      const x: Delivery = r.delivery
      if (x?.status === 'ok') toast(t('测试送到了（HTTP {code}）', { code: x.code ?? '' }))
      else toast(t('测试没送到：{error}', { error: x?.error || '' }), true)
    })
    setBusy(false)
  }
  if (editing) return <HookForm h={h} all={all} privateOk={privateOk} onCancel={() => setEditing(false)} onSaved={() => { setEditing(false); onChange() }} />
  const [label, cls] = h.last ? STATUS[h.last.status] || [h.last.status, ''] : [t('还没发过'), '']
  return <div className="ch-card">
    <div className="ch-head">
      <span className="ch-name"><b>{h.name || h.url}</b><span className="oh-url">{h.url}</span></span>
      <span className={'pill ' + cls} title={h.last?.error || ''}>{label}</span>
      <span className="grow" />
      {!ro && <label className="switch" title={h.enabled ? t('停用') : t('启用')}>
        <input type="checkbox" checked={h.enabled} onChange={() => act(() => api(`/api/outhooks/${h.id}`, { method: 'PUT', body: { enabled: !h.enabled } }))} /><span />
      </label>}
    </div>
    <div className="oh-tags">
      {h.events.map(e => <span key={e} className="chip">{EVENT_NAMES[e] || e}</span>)}
      {h.private && <span className="chip">{t('内网')}</span>}
    </div>
    {h.last?.status === 'failed' && h.last.error && <div className="error-line">{h.last.error}</div>}
    <div className="row-actions">
      {!ro && <button className="btn small" disabled={busy} onClick={test}>{busy ? t('正在发…') : t('发测试')}</button>}
      <button className="btn small" onClick={() => log ? setLog(null) : loadLog()}>{log ? t('收起记录') : t('投递记录')}</button>
      {!ro && <button className="ghost-btn" onClick={() => setEditing(true)}>{t('编辑')}</button>}
      {!ro && <button className="ghost-btn" onClick={async () => await ask(t('删除对外通知「{name}」？', { name: h.name || h.url }), { ok: t('删除'), danger: true }) &&
        act(() => api(`/api/outhooks/${h.id}`, { method: 'DELETE' }))}>{t('删除')}</button>}
    </div>
    {log && <div className="oh-log">
      {!log.length && <p className="muted small">{t('还没有投递记录')}</p>}
      {log.map(x => <DeliveryRow key={x.id} x={x} ro={ro} onRetry={() => act(() => api(`/api/outhooks/deliveries/${x.id}/retry`, { method: 'POST' }))} />)}
    </div>}
  </div>
}

function DeliveryRow({ x, ro, onRetry }: { x: Delivery; ro: boolean; onRetry: () => void }) {
  const [open, setOpen] = useState(false)
  const [label, cls] = STATUS[x.status] || [x.status, '']
  const detail = x.status === 'retrying' && x.next_at ? t('第 {n} 次没成功，{time} 再试', { n: x.attempts, time: when(x.next_at) })
    : x.error || (x.code ? `HTTP ${x.code}` : '')
  return <div className="oh-row">
    <div className="oh-row-head" onClick={() => setOpen(!open)}>
      <span className={'pill ' + cls}>{label}</span>
      <span>{EVENT_NAMES[x.event] || x.event}</span>
      <span className="muted small">{when(x.created)}</span>
      <span className="muted small oh-detail">{detail}</span>
      <span className="grow" />
      {!ro && x.status !== 'pending' && <button className="ghost-btn" onClick={e => { e.stopPropagation(); onRetry() }}>{t('重发')}</button>}
    </div>
    {open && <pre className="m-copy oh-body">{JSON.stringify(x.body, null, 2)}</pre>}
  </div>
}
