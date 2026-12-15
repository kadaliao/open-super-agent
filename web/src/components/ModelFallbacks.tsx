import { useEffect, useState } from 'react'
import { api, setSettings, useStore } from '../store'
import { Icon } from '../icons'
import { locale, t } from '../i18n'
import type { Cooling, Message, Settings as S } from '../types'
import { ModelIcon, ModelPicker } from './ModelSettings'
import { Section, useToast } from './settingsKit'
import '../model.css'

// 备用模型（server 的 fallback.rs）：设置里给对话、后台任务排一串备用；正在冷却的模型；换过模型的回复下面那句小字

export const MAX_FALLBACKS = 5

// 换模型的原因（fallback.rs 的 Kind::code）
export const WHY: Record<string, string> = {
  quota: t('额度或余额用完了'), rate: t('请求太多，被限流了'), down: t('服务出故障或连不上'),
  auth: t('密钥无效或没有权限'), missing: t('没有这个模型'),
}

const clock = (ts: number) => new Date(ts * 1000).toLocaleTimeString(locale, { hour: '2-digit', minute: '2-digit' })

// 正在冷却的模型：设置里一份，打开着的时候每 20 秒刷新一次（冷却只在服务端内存里，随时会变）
export function useCooling() {
  const init = useStore(x => (x.settings as S).cooling) || []
  const [list, setList] = useState<Cooling[]>(init)
  useEffect(() => {
    const f = () => api<{ cooling: Cooling[] }>('/api/models/cooling').then(r => setList(r.cooling)).catch(() => {})
    f(); const timer = setInterval(f, 20000); return () => clearInterval(timer)
  }, [])
  const retry = async (c: Cooling) => setList((await api('/api/models/cooling/reset', { method: 'POST', body: { provider: c.provider, model: c.model } })).cooling)
  return { list, retry }
}

// named：写出是哪个模型（标题行上说的是上面选的那个主模型）
function CoolChip({ c, named }: { c?: Cooling; named?: boolean }) {
  if (!c) return null
  return <span className="chip warn" title={c.error}><Icon name="hourglass" size={12} />
    {named ? t('{model} 在冷却，到 {time}', { model: c.model, time: clock(c.until) }) : t('冷却到 {time}', { time: clock(c.until) })}</span>
}

// 一个角色的备用模型：按顺序试，排在前面的先用
export function Fallbacks({ role }: { role: string }) {
  const s = useStore(x => x.settings) as S
  const toast = useToast()
  const { list: cooling } = useCooling()
  const [adding, setAdding] = useState(false)
  const list = s.roles[role]?.fallbacks || []
  const save = async (next: { provider: string; model: string }[]) => {
    try { setSettings(await api('/api/settings', { method: 'PUT', body: { roles: { [role]: { fallbacks: next } } } })); toast(t('已保存，马上生效')) }
    catch (e: any) { toast(e.message, true) }
  }
  const cool = (p: string, m: string) => cooling.find(c => c.provider === p && c.model === m)
  const main = s.roles[role]
  return (
    <div className="fb">
      <div className="fb-head">
        <b>{t('备用模型')}</b>
        <span>{list.length ? t('上面的模型出错（额度用完、限流、出故障）时按顺序换') : t('没有备用：上面的模型出错时 Bot 就停下了')}</span>
        <CoolChip named c={main && cool(main.provider, main.model)} />
      </div>
      {list.map((f, i) => {
        const gone = !s.providers.some(p => p.name === f.provider)
        return (
          <div className="fb-row" key={f.provider + '/' + f.model}>
            <span className="fb-n">{i + 1}</span>
            <ModelPicker kind="chat" value={f} onChange={(provider, model) => save(list.map((x, j) => (j === i ? { provider, model } : x)))} />
            {gone && <span className="chip bad" title={t('这个服务已经删了，轮到它时跳过')}>{t('服务已删除')}</span>}
            <CoolChip c={cool(f.provider, f.model)} />
            <span className="grow" />
            {i > 0 && <button className="icon-btn" title={t('往前挪')} aria-label={t('往前挪')}
              onClick={() => save(list.map((x, j) => (j === i - 1 ? list[i] : j === i ? list[i - 1] : x)))}><Icon name="arrow-up" size={14} /></button>}
            <button className="icon-btn" title={t('去掉')} aria-label={t('去掉')} onClick={() => save(list.filter((_, j) => j !== i))}><Icon name="x" size={14} /></button>
          </div>)
      })}
      {adding && <div className="fb-row">
        <span className="fb-n">{list.length + 1}</span>
        <ModelPicker kind="chat" value={{ provider: '', model: '' }} onChange={(provider, model) => { setAdding(false); save([...list, { provider, model }]) }} />
        <span className="grow" />
        <button className="icon-btn" title={t('取消')} aria-label={t('取消')} onClick={() => setAdding(false)}><Icon name="x" size={14} /></button>
      </div>}
      {!adding && list.length < MAX_FALLBACKS &&
        <button className="link-btn small fb-add" onClick={() => setAdding(true)}><Icon name="plus" size={13} />{t('加一个备用模型')}</button>}
    </div>
  )
}

// 设置 → 模型：换下来正在冷却的模型，到点自动再试，也能现在重试
export function CoolingList() {
  const s = useStore(x => x.settings) as S
  const toast = useToast()
  const { list, retry } = useCooling()
  if (!list.length) return null
  return (
    <Section title={t('正在冷却的模型')} desc={t('出错换下来的模型先歇一会儿，到点自动再试。新的对话和任务会先用没在冷却的。')}>
      <div className="card-list">{list.map(c => {
        const prov = s.providers.find(p => p.name === c.provider)
        return (
          <div className="cool-row" key={c.provider + '/' + c.model}>
            <ModelIcon prov={prov} model={c.model} size={22} />
            <span className="cool-main">
              <b>{c.model}</b>
              <span title={c.error}>{prov?.title || c.provider} · {WHY[c.why] || c.reason} · {t('到 {time}', { time: clock(c.until) })}</span>
            </span>
            <button className="btn tiny" onClick={() => retry(c).then(() => toast(t('下一次会先试 {model}', { model: c.model }))).catch(e => toast(e.message, true))}>
              <Icon name="refresh" size={13} />{t('现在重试')}</button>
          </div>)
      })}</div>
    </Section>
  )
}

// 回复、任务结果下面：这次换过模型（meta.switched）
export function ModelNote({ m }: { m: Message }) {
  const w = m.meta.switched as { provider: string; model: string; title: string; from: string; why: string } | undefined
  if (!w) return null
  return (
    <div className="model-note" title={`${w.title} · ${w.model}`}>
      <Icon name="refresh" size={12} />
      <span>{t('{from} {why}，这次用的是 {model}', { from: w.from, why: WHY[w.why] || WHY.down, model: w.model })}</span>
    </div>
  )
}
