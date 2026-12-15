import { useEffect, useState } from 'react'
import { api } from '../store'
import { Icon } from '../icons'
import { t } from '../i18n'
import { Section, useToast } from './settingsKit'
import '../net.css'

// 设置 → 网络代理：跟随系统（默认）/ 手动 / 不用代理。保存前能测、能找本机已有的代理（netproxy.rs）
type Mode = 'system' | 'manual' | 'off'
type Proxy = {
  mode: Mode; url: string; username: string; has_password: boolean; bypass: string[]; locked: boolean
  current: { source: string; http: string | null; https: string | null; bypass: string[] }
}
type Found = { source: string; url: string; auth: boolean }
type Result = { name: string; url: string; ok: boolean; proxy?: boolean; status?: number; ms?: number; error?: string }

const MODES: [Mode, string, string][] = [
  ['system', t('跟随系统'), t('用系统设置和环境变量里的代理（HTTPS_PROXY 等）；都没有就直接连')],
  ['manual', t('手动设置'), t('用下面填的代理')],
  ['off', t('不用代理'), t('一律直接连接')],
]

function sourceText(c: Proxy['current']) {
  const via = c.https || c.http
  if (!via) return c.source === 'off' ? t('现在不用代理，直接连接') : t('现在没有代理，直接连接')
  const from = c.source === 'env' ? t('环境变量') : c.source === 'macos' ? t('macOS 系统代理') : t('手动设置')
  return t('现在走 {url}（{from}）', { url: via, from })
}

export default function ProxySettings() {
  const toast = useToast()
  const [p, setP] = useState<Proxy | null>(null)
  const [mode, setMode] = useState<Mode>('system')
  const [url, setUrl] = useState('')
  const [user, setUser] = useState('')
  const [pass, setPass] = useState('')
  const [bypass, setBypass] = useState('')
  const [found, setFound] = useState<Found[] | null>(null)
  const [finding, setFinding] = useState(false)
  const [testing, setTesting] = useState(false)
  const [results, setResults] = useState<Result[] | null>(null)
  const [err, setErr] = useState('')
  const fill = (x: Proxy) => {
    setP(x); setMode(x.mode); setUrl(x.url); setUser(x.username); setPass(''); setBypass(x.bypass.join('\n'))
  }
  useEffect(() => { api<Proxy>('/api/proxy').then(fill).catch(e => toast(e.message, true)) }, [])
  if (!p) return <p className="muted small">{t('加载中…')}</p>
  const body = () => ({ mode, url, username: user, ...(pass ? { password: pass } : {}), bypass })
  const dirty = mode !== p.mode || url !== p.url || user !== p.username || !!pass || bypass !== p.bypass.join('\n')
  const save = async () => {
    setErr('')
    try { fill(await api<Proxy>('/api/proxy', { method: 'PUT', body: body() })); toast(t('已保存，马上生效')) }
    catch (e: any) { setErr(e.message) }
  }
  const test = async () => {
    setErr(''); setResults(null); setTesting(true)
    try { setResults((await api('/api/proxy/test', { method: 'POST', body: body() })).results) }
    catch (e: any) { setErr(e.message) }
    setTesting(false)
  }
  const find = async () => {
    setErr(''); setFinding(true)
    try { setFound((await api('/api/proxy/detect')).found) } catch (e: any) { setErr(e.message) }
    setFinding(false)
  }
  const use = (f: Found) => { setMode('manual'); setUrl(f.url); setResults(null) }
  const ro = p.locked
  return <>
    <Section title={t('怎么连外网')} desc={sourceText(p.current)}>
      {ro && <p className="muted small">{t('演示模式下不能改网络代理。')}</p>}
      <div className="np-modes" role="radiogroup">
        {MODES.map(([v, label, desc]) => (
          <label key={v} className={'np-mode' + (mode === v ? ' on' : '')}>
            <input type="radio" name="np-mode" checked={mode === v} disabled={ro} onChange={() => { setMode(v); setResults(null) }} />
            <span><b>{label}</b><span className="muted small">{desc}</span></span>
          </label>))}
      </div>
      {mode === 'manual' && <div className="np-form">
        <label className="field">{t('代理地址')}
          <input value={url} disabled={ro} onChange={e => setUrl(e.target.value)} placeholder="http://127.0.0.1:7890" spellCheck={false} autoCapitalize="off" />
          <span className="muted small">{t('支持 HTTP、HTTPS、SOCKS5，比如 http://127.0.0.1:7890、socks5://127.0.0.1:1080。可以整条粘贴（带用户名密码的也行）。')}</span>
        </label>
        <div className="np-pair">
          <label className="field">{t('用户名（可选）')}
            <input value={user} disabled={ro} onChange={e => setUser(e.target.value)} autoComplete="off" autoCapitalize="off" />
          </label>
          <label className="field">{t('密码（可选）')}
            <input type="password" value={pass} disabled={ro} onChange={e => setPass(e.target.value)} autoComplete="new-password"
              placeholder={p.has_password && user === p.username ? t('已保存，不改就留空') : ''} />
          </label>
        </div>
        <label className="field">{t('不走代理的地址')}
          <textarea rows={3} value={bypass} disabled={ro} onChange={e => setBypass(e.target.value)} placeholder={'example.com\n10.8.0.0/16'} spellCheck={false} />
          <span className="muted small">{t('一行一个，域名含子域名。本机和局域网始终直接连接，不用写。')}</span>
        </label>
      </div>}
      {!ro && <div className="row-actions np-actions">
        <button className="btn primary" disabled={!dirty} onClick={save}>{t('保存')}</button>
        <button className="btn" disabled={testing} onClick={test}><Icon name="activity" size={14} />{testing ? t('正在测试…') : t('测试')}</button>
        <button className="btn" disabled={finding} onClick={find}><Icon name="search" size={14} />{finding ? t('正在找…') : t('找找本机的代理')}</button>
      </div>}
      {err && <div className="error-line">{err}</div>}
      {results && <div className="np-results">
        {results.map(r => (
          <div key={r.url} className={'np-result ' + (r.ok ? 'ok' : 'bad')}>
            <Icon name={r.ok ? 'check' : 'x'} size={15} />
            <b>{r.name}</b>
            <span className="muted">{r.ok ? t('通了 · {ms} 毫秒{via}', { ms: r.ms ?? 0, via: r.proxy ? '' : t('（直接连接）') }) : r.error}</span>
          </div>))}
      </div>}
      {found && <div className="np-found">
        {!found.length && <p className="muted small">{t('没在这台机器上找到代理。代理软件开着的话，看看它的设置里写的端口，手动填进来。')}</p>}
        {found.map(f => (
          <div key={f.url} className="kv">
            <span><code>{f.url}</code> <span className="muted small">{f.source}{f.auth ? ' · ' + t('带密码') : ''}</span></span>
            <button className="ghost-btn" onClick={() => use(f)}>{t('用这个')}</button>
          </div>))}
      </div>}
    </Section>
    <p className="muted small">{t('模型、搜索、读网页、链接卡片、技能导入、推送、远程应用、聊天软件都走这里的设置，应用的子进程也会拿到代理环境变量。Docker 里的电脑和你自己的浏览器不归它管。')}</p>
  </>
}
