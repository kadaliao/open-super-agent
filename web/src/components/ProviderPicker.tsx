import { useEffect, useState } from 'react'
import { api, setSettings, useStore } from '../store'
import { Icon } from '../icons'
import { lang, t } from '../i18n'
import type { LocalFound, Preset, Settings as S } from '../types'
import { ProviderBadge } from './ModelSettings'
import { useToast } from './settingsKit'
import '../model.css'

// 添加模型服务时选服务商：本机找到的放最前面（点一下就加上），下面按国内、国际、聚合平台、本机分组，能搜索

const GROUPS: [string, string][] = [['cn', t('国内')], ['intl', t('国际')], ['hub', t('聚合平台')], ['local', t('本机')], ['', t('其他')]]
const SEP = lang === 'en' ? ', ' : '、'

// 本机找到的模型服务（服务端探的，演示模式和服务器锁下不探）；onAdded：加上以后接着做什么（选模型）
export function LocalFoundList({ onAdded }: { onAdded: (name: string) => void }) {
  const toast = useToast()
  const [found, setFound] = useState<LocalFound[] | null>(null)
  const [busy, setBusy] = useState('')
  useEffect(() => { api<{ items: LocalFound[] }>('/api/providers/local').then(r => setFound(r.items)).catch(() => setFound([])) }, [])
  if (!found?.length) return null
  const add = async (f: LocalFound) => {
    setBusy(f.base_url)
    try {
      const r = await api('/api/providers', { method: 'POST', body: { preset: f.preset, title: f.title, base_url: f.base_url } })
      setSettings(r.settings)
      toast(t('已添加 {name}', { name: f.title }))
      onAdded(r.name)
    } catch (e: any) { toast(e.message, true) }
    setBusy('')
  }
  return (
    <div className="local-found">
      {found.map(f => (
        <div key={f.base_url} className="onb-card local-card">
          <ProviderBadge preset={f.preset} url={f.base_url} title={f.title} size={36} />
          <span className="onb-card-text">
            <b>{f.models ? t('找到了 {name}，{n} 个模型', { name: f.title, n: f.models }) : t('找到了 {name}，还没有模型', { name: f.title })}</b>
            <span>{f.base_url}{f.sample.length ? ' · ' + f.sample.join(SEP) : ''}</span>
          </span>
          {f.added ? <span className="chip ok"><Icon name="check" size={13} />{t('已添加')}</span>
            : <button className="btn primary tiny" disabled={!!busy} onClick={() => add(f)}>{busy === f.base_url ? t('添加中…') : t('添加')}</button>}
        </div>))}
    </div>
  )
}

export function PresetPicker({ onPick, onAdded }: { onPick: (p: Preset) => void; onAdded: (name: string) => void }) {
  const presets = useStore(x => (x.settings as S).presets)
  const [q, setQ] = useState('')
  const lq = q.trim().toLowerCase()
  const group = (p: Preset) => GROUPS.find(g => g[0] === (p.group || ''))?.[1]
  const hit = (p: Preset) => !lq || [p.title, p.desc, p.id, p.base_url, group(p)].some(x => (x || '').toLowerCase().includes(lq))
  const shown = presets.filter(p => p.id === 'custom' || hit(p))   // “其他”一直在
  return (
    <div className="pp">
      <LocalFoundList onAdded={onAdded} />
      <div className="pp-search">
        <Icon name="search" size={14} />
        <input value={q} placeholder={t('搜索服务商，比如 Kimi、Groq、本机')} onChange={e => setQ(e.target.value)} />
      </div>
      {shown.length <= 1 && <p className="muted small">{t('没找到。列表里没有的选“其他”，任何兼容 OpenAI 接口的都能用。')}</p>}
      {GROUPS.map(([g, name]) => {
        const items = shown.filter(p => (p.group || '') === g)
        return items.length > 0 && (
          <div key={g} className="pp-group">
            {g && <h4>{name}</h4>}
            <div className="preset-cards">
              {items.map(p => (
                <button key={p.id} className="preset-card" onClick={() => onPick(p)}>
                  <ProviderBadge preset={p.id} url={p.base_url} title={p.title} size={36} />
                  <span><b>{p.title}</b><span>{p.desc}</span></span>
                </button>))}
            </div>
          </div>)
      })}
    </div>
  )
}
