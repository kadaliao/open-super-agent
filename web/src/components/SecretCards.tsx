// 密钥这条线在界面上的几样东西，逻辑都在这个文件里，Chat.tsx / Composer.tsx 只加几行：
// - 密钥卡片（Bot 用 request_secret 要密钥）：密码框，值直接 POST /api/approvals/{id}/answer 存进保险库，不走 approve 的 note
// - 应用中途提问的卡片（MCP elicitation）：按应用给的表单画输入框，或者给一个要打开的 https 链接（点了才开）
// - 带密钥的命令的确认卡片上一行说明（用了哪几个密钥）
// - 输入框里粘贴、要发出去的字里认出密钥时的提醒：存进保险库换成 [保险库:名字]，或者照样发
// - 应用的提示词模板：/ 菜单里的项，选了填参数、展开，看过以后放进输入框
import { useEffect, useRef, useState } from 'react'
import { api, approve, showTask, useStore } from '../store'
import type { App, Approval, ElicitField } from '../types'
import { t, tn } from '../i18n'
import { Icon } from '../icons'
import { isEnter } from '../keys'
import { findSecret } from '../secretDetect'
import '../secrets.css'

const NAME = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/
const RESERVED = /^(LLM_KEY_|OAUTH_|WEB_|CHANNEL_|EVENT_|INSTABOX_API_KEY$)/i   // 应用和系统自己的密钥，和 secrets.rs 的一样
const mark = (ok: boolean) => <Icon name={ok ? 'check' : 'x'} size={14} className="lead" />
const answer = (id: number, body: any) => api(`/api/approvals/${id}/answer`, { method: 'POST', body })

function Head({ icon, label, tone = 'warn', children }: { icon: string; label: string; tone?: string; children: React.ReactNode }) {
  return (
    <div className="approval-title">
      <Icon name={icon} size={16} />
      <span className="approval-title-text">{children}</span>
      <span className={'tag ' + tone}>{label}</span>
    </div>
  )
}

function From({ a, inTask }: { a: Approval; inTask?: boolean }) {
  if (inTask) return null
  if (typeof a.task_id !== 'number') return null   // 对话里直接要的（不在任务里）
  return <div className="approval-src">{tn('来自任务 {id}：{goal}', { id: <button className="link-btn" onClick={() => showTask(a.task_id)}>#{a.task_id}</button>, goal: a.goal })}</div>
}

function Expires({ a }: { a: Approval }) {
  if (!a.expires) return null
  return <div className="approval-note">{t('后台任务，{time} 前没处理就不再等', { time: new Date(a.expires * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }) })}</div>
}

const ended = (a: Approval) => a.status === 'expired' ? t('超时了，不再等') : a.status === 'cancelled' ? t('任务已取消') : ''

// Bot 要一个密钥
export function SecretCard({ a, inTask }: { a: Approval; inTask?: boolean }) {
  const bot = useStore(s => s.bots.find(b => b.id === a.bot_id))
  const s = a.secret || { name: '', why: '' }
  const [value, setValue] = useState('')
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  if (a.status && a.status !== 'pending') {
    const done = a.status === 'approved' ? <>{mark(true)}{t('已存进保险库：')}<code>{s.name}</code></>
      : <>{mark(false)}{ended(a) || t('没有给密钥')} <code>{s.name}</code></>
    return <div className="sys-line">{done}</div>
  }
  const submit = async () => {
    if (!value.trim() || busy) return
    setBusy(true); setErr('')
    try { await answer(a.id, { value }); setValue('') } catch (e: any) { setErr(e.message) } finally { setBusy(false) }
  }
  return (
    <div className="approval-card secret">
      <Head icon="key" label={t('等你填')}>{t('{name} 要一个密钥', { name: bot?.name || 'Bot' })}</Head>
      <From a={a} inTask={inTask} />
      <div className="secret-what"><code>{s.name}</code><span>{s.why}</span></div>
      <input className="secret-input" type="password" value={value} onChange={e => setValue(e.target.value)} placeholder={t('把密钥粘贴在这里')}
        autoComplete="off" spellCheck={false} data-1p-ignore data-lpignore="true" aria-label={t('密钥')} onKeyDown={e => { if (isEnter(e)) submit() }} />
      <div className="approval-note">{t('值直接存进保险库，Bot 看不到，也不会进聊天记录。不要把密钥发在对话里。')}{s.exists ? ' ' + t('保险库里已经有 {name}，填了会替换掉。', { name: s.name }) : ''}</div>
      <Expires a={a} />
      {err && <div className="approval-note bad">{err}</div>}
      <div className="approval-actions">
        <button className="btn" onClick={() => approve(a.id, false)}>{t('不给')}</button>
        <span className="grow" />
        <button className="btn primary" disabled={!value.trim() || busy} onClick={submit}>{t('存进保险库')}</button>
      </div>
    </div>
  )
}

function Field({ f, value, set }: { f: ElicitField; value: any; set: (v: any) => void }) {
  const label = <span className="elicit-label">{f.title || f.key}{f.required && <b className="req">*</b>}</span>
  const desc = f.description ? <span className="muted small">{f.description}</span> : null
  if (f.type === 'boolean') {
    return <label className="elicit-field check"><input type="checkbox" checked={!!value} onChange={e => set(e.target.checked)} />{label}{desc}</label>
  }
  if (f.multi) {
    const list: string[] = Array.isArray(value) ? value : []
    return (
      <div className="elicit-field">{label}{desc}
        <div className="elicit-opts">{(f.options || []).map(o => (
          <label key={o.value} className="check"><input type="checkbox" checked={list.includes(o.value)}
            onChange={e => set(e.target.checked ? [...list, o.value] : list.filter(x => x !== o.value))} />{o.title}</label>))}
        </div>
      </div>
    )
  }
  if (f.options) {
    return (
      <label className="elicit-field">{label}{desc}
        <select value={value ?? ''} onChange={e => set(e.target.value)}>
          <option value="">{t('请选择')}</option>
          {f.options.map(o => <option key={o.value} value={o.value}>{o.title}</option>)}
        </select>
      </label>
    )
  }
  const type = f.type === 'number' || f.type === 'integer' ? 'number' : f.format === 'date' ? 'date' : f.format === 'email' ? 'email' : f.format === 'uri' ? 'url' : 'text'
  return (
    <label className="elicit-field">{label}{desc}
      <input type={type} value={value ?? ''} onChange={e => set(e.target.value)} min={f.minimum} max={f.maximum} step={f.type === 'integer' ? 1 : undefined}
        maxLength={f.maxLength} autoComplete="off" />
    </label>
  )
}

// 应用在一次工具调用当中问你（MCP elicitation）
export function ElicitCard({ a, inTask }: { a: Approval; inTask?: boolean }) {
  const e = a.elicit!
  const fields = e.form?.fields || []
  const [vals, setVals] = useState<Record<string, any>>(() => Object.fromEntries(fields.filter(f => f.default !== undefined).map(f => [f.key, f.default])))
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  if (a.status && a.status !== 'pending') {
    const done = a.status === 'approved' ? <>{mark(true)}{e.mode === 'url' ? t('已打开链接') : t('已回答')}</> : <>{mark(false)}{ended(a) || (e.mode === 'url' ? t('没打开链接') : t('没回答'))}</>
    return <div className="sys-line">{done}{tn('（应用 {app}）', { app: <b>@{e.app}</b> })}</div>
  }
  const send = async (body: any) => {
    setBusy(true); setErr('')
    try { await answer(a.id, body) } catch (x: any) { setErr(x.message) } finally { setBusy(false) }
  }
  const head = <Head icon={e.mode === 'url' ? 'external' : 'message'} tone="info" label={e.mode === 'url' ? t('等你决定') : t('等你回答')}>
    {tn('应用 {app} 在问你', { app: <b>@{e.app}</b> })}{e.title && e.title !== e.app ? <span className="muted"> · {e.title}</span> : null}</Head>
  if (e.mode === 'url') {
    return (
      <div className="approval-card elicit">
        {head}
        <From a={a} inTask={inTask} />
        {e.message && <div className="q-text">{e.message}</div>}
        <div className="elicit-url"><Icon name="globe" size={14} /><b>{e.host}</b><span className="muted">{e.url}</span></div>
        <div className="approval-note">{t('点“打开”会在新窗口打开这个网站，在那里做完就行。认得这个网站、确实是你要做的事再打开。')}</div>
        <Expires a={a} />
        {err && <div className="approval-note bad">{err}</div>}
        <div className="approval-actions">
          <button className="btn" onClick={() => approve(a.id, false)}>{t('不打开')}</button>
          <span className="grow" />
          <button className="btn primary" disabled={busy} onClick={() => { window.open(e.url, '_blank', 'noopener,noreferrer'); send({}) }}>{t('打开')}</button>
        </div>
      </div>
    )
  }
  return (
    <div className="approval-card elicit">
      {head}
      <From a={a} inTask={inTask} />
      {e.message && <div className="q-text">{e.message}</div>}
      <div className="elicit-form">
        {fields.map(f => <Field key={f.key} f={f} value={vals[f.key]} set={v => setVals(x => ({ ...x, [f.key]: v }))} />)}
      </div>
      <div className="approval-note">{t('填的内容会交给这个应用。它不该在这里问密码、密钥，问了 osa 也不会转给你。')}</div>
      <Expires a={a} />
      {err && <div className="approval-note bad">{err}</div>}
      <div className="approval-actions">
        <button className="btn" onClick={() => approve(a.id, false)}>{t('不回答')}</button>
        <span className="grow" />
        <button className="btn primary" disabled={busy} onClick={() => send({ content: vals })}>{t('提交')}</button>
      </div>
    </div>
  )
}

export function SecretOrElicit({ a, inTask }: { a: Approval; inTask?: boolean }) {
  return a.kind === 'secret' ? <SecretCard a={a} inTask={inTask} /> : <ElicitCard a={a} inTask={inTask} />
}

// 带密钥的命令：确认卡片上写明用到哪几个
export function SecretUseNote({ a }: { a: Approval }) {
  const names = a.secrets || []
  if (!names.length) return null
  return (
    <div className="approval-note secret-use"><Icon name="key" size={13} />
      <span>{tn('会用保险库里的 {names}：作为环境变量给这一步，Bot 看不到值。', { names: <>{names.map((n, i) => <code key={n}>{i ? ' ' : ''}{n}</code>)}</> })}
        {(a.scopes || []).includes('always') ? ' ' + t('“总是允许”只对这几个密钥加这个命令前缀。') : ''}</span>
    </div>
  )
}

// ---------- 输入框里认出密钥 ----------
// mode：paste 刚粘贴进来（提醒一下，不拦着打字）；send 要发出去时认出来的（先停下）
export function SecretGuard({ text, mode, onClose, onReplace, onSendAnyway }: {
  text: string; mode: 'paste' | 'send'; onClose: () => void; onReplace: (next: string) => void; onSendAnyway: () => void
}) {
  const hit = findSecret(text)
  const [names, setNames] = useState<string[] | null>(null)
  const [name, setName] = useState('')
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  useEffect(() => { api<{ name: string }[]>('/api/vault').then(v => setNames(v.map(x => x.name))).catch(() => setNames([])) }, [])
  useEffect(() => {   // 建议的名字：保险库里有了就加个编号
    if (!hit || !names) return
    let n = hit.name, i = 2
    while (names.includes(n)) n = `${hit.name}_${i++}`
    setName(n)
  }, [hit?.name, names])
  useEffect(() => { if (!hit) onClose() }, [!!hit])
  if (!hit) return null
  const ok = NAME.test(name) && !RESERVED.test(name)
  const save = async () => {
    if (!ok || busy) return
    setBusy(true); setErr('')
    try {
      await api(`/api/vault/${encodeURIComponent(name)}`, { method: 'PUT', body: { value: text.slice(hit.start, hit.end) } })
      onReplace(text.slice(0, hit.start) + `[保险库:${name}]` + text.slice(hit.end))   // i18n-ignore：给 Bot 看的标记，和服务端脱敏的写法一样
    } catch (e: any) { setErr(e.message) } finally { setBusy(false) }
  }
  return (
    <div className="secret-guard" role="alert">
      <div className="secret-guard-text"><Icon name="key" size={15} />
        <span>{t('这里像是一个 {kind}。发出去就留在聊天记录里，收不回来。存进保险库，消息里换成它的名字，Bot 要用时在命令里用。', { kind: t(hit.kind) })}</span></div>
      <div className="secret-guard-row">
        <input value={name} onChange={e => setName(e.target.value.trim())} spellCheck={false} aria-label={t('存进保险库用的名字')} />
        <button className="btn primary" disabled={!ok || busy} onClick={save}>{t('存进保险库')}</button>
        <button className="btn" onClick={mode === 'send' ? onSendAnyway : onClose}>{mode === 'send' ? t('照样发') : t('不用了')}</button>
      </div>
      {names?.includes(name) && <div className="secret-guard-note">{t('保险库里已经有 {name}，存了会替换掉。', { name })}</div>}
      {!ok && name && <div className="secret-guard-note bad">{t('名字只能用字母、数字和下划线，不能以数字开头，也不能用应用和系统自己的名字')}</div>}
      {err && <div className="secret-guard-note bad">{err}</div>}
    </div>
  )
}

// ---------- 应用的提示词模板 ----------
export const PROMPT = 'prompt:'

/** / 菜单里应用的提示词模板 */
export function promptItems(apps: App[], q: string) {
  const low = q.toLowerCase()
  return apps.filter(a => a.connected).flatMap(a => (a.prompts || [])
    .filter(p => p.name.toLowerCase().startsWith(low) || (p.title || '').toLowerCase().includes(low) && !!low)
    .map(p => ({ key: `${PROMPT}${a.name}/${p.name}`, label: '/' + p.name, hint: `@${a.name}` + (p.title || p.description ? ' · ' + (p.title || p.description) : '') })))
}

// 选了一个提示词模板：填参数 → 展开 → 看过以后放进输入框（发不发由你）
export function PromptDialog({ which, onFill, onClose }: { which: string; onFill: (text: string) => void; onClose: () => void }) {
  const [app, name] = [which.slice(0, which.indexOf('/')), which.slice(which.indexOf('/') + 1)]
  const p = useStore(s => s.apps.find(a => a.name === app)?.prompts?.find(x => x.name === name))
  const [vals, setVals] = useState<Record<string, string>>({})
  const [out, setOut] = useState<{ text: string; omitted: number; truncated: boolean } | null>(null)
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  const started = useRef(false)
  const expand = async () => {
    setBusy(true); setErr('')
    try { setOut(await api(`/api/prompts/${encodeURIComponent(app)}/${encodeURIComponent(name)}`, { method: 'POST', body: { arguments: vals } })) }
    catch (e: any) { setErr(e.message) } finally { setBusy(false) }
  }
  useEffect(() => {   // 不用填参数的直接展开
    if (p && !p.arguments.length && !started.current) { started.current = true; expand() }
  }, [p])
  useEffect(() => {
    const key = (e: KeyboardEvent) => { if (e.key === 'Escape') { e.stopImmediatePropagation(); onClose() } }
    window.addEventListener('keydown', key, true)
    return () => window.removeEventListener('keydown', key, true)
  }, [])
  const missing = (p?.arguments || []).some(x => x.required && !vals[x.name]?.trim())
  return (
    <div className="modal-bg" onMouseDown={e => e.target === e.currentTarget && onClose()}>
      <div className="modal small prompt-dialog" role="dialog" aria-modal="true">
        <h3>/{name} <span className="muted small">@{app}</span></h3>
        {!p ? <p className="muted">{t('这个提示词模板已经没有了')}</p> : <>
          {(p.title || p.description) && <p className="muted small">{p.title}{p.title && p.description ? ' · ' : ''}{p.description}</p>}
          {!out && p.arguments.map(x => (
            <label key={x.name} className="elicit-field">
              <span className="elicit-label">{x.title || x.name}{x.required && <b className="req">*</b>}</span>
              {x.description && <span className="muted small">{x.description}</span>}
              <input value={vals[x.name] || ''} onChange={e => setVals(v => ({ ...v, [x.name]: e.target.value }))} autoFocus={x === p.arguments[0]}
                onKeyDown={e => { if (isEnter(e) && !missing) expand() }} />
            </label>))}
          {out && <>
            <pre className="prompt-preview">{out.text}</pre>
            <p className="muted small">{tn('上面的内容是应用 {app} 给的。放进输入框后可以改，按发送才会发给 Bot。', { app: <b>@{app}</b> })}
              {out.omitted ? ' ' + t('有 {n} 段图片或文件放不进输入框，没带上。', { n: out.omitted }) : ''}{out.truncated ? ' ' + t('太长了，只取了前面一部分。') : ''}</p>
          </>}
        </>}
        {err && <p className="approval-note bad">{err}</p>}
        <div className="modal-actions">
          <button className="btn" onClick={onClose}>{t('取消')}</button>
          {p && !out && <button className="btn primary" disabled={busy || missing} onClick={expand}>{busy ? t('展开中…') : t('展开成文字')}</button>}
          {out && <button className="btn primary" autoFocus onClick={() => onFill(out.text)}>{t('放进输入框')}</button>}
        </div>
      </div>
    </div>
  )
}
