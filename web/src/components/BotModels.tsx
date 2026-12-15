import { useState } from 'react'
import { api, useStore } from '../store'
import { t, tc } from '../i18n'
import type { Bot, Settings as S } from '../types'
import { ListsCtx, ModelPicker, useLists } from './ModelSettings'
import '../model.css'

// Bot 详情里的“模型”：对话、后台任务各能选一个，默认跟随设置（server 的 fallback.rs）。
// 群聊里各用各的；备用模型照设置里的；选的服务被删了就退回跟随设置
export function BotModels({ bot }: { bot: Bot }) {
  const s = useStore(x => x.settings) as S | null
  const ctx = useLists(s?.providers || [])
  const [msg, setMsg] = useState<{ text: string; bad?: boolean } | null>(null)   // Bot 面板里没有设置页的提示条，就地写一句
  if (!s || !bot.models) return null   // 旧版服务没有这一项
  const save = async (role: 'router' | 'worker', provider: string, model: string) => {
    try {
      await api(`/api/bots/${bot.id}`, { method: 'PATCH', body: { models: { [role]: provider ? { provider, model } : null } } })
      setMsg({ text: t('已保存，下一轮开始用') }); setTimeout(() => setMsg(null), 1800)
    } catch (e: any) { setMsg({ text: e.message, bad: true }) }
  }
  const rows: ['router' | 'worker', string][] = [['router', tc('role', '对话')], ['worker', tc('role', '后台任务')]]
  return (
    <ListsCtx.Provider value={ctx}>
      <div className="bot-models">
        {rows.map(([role, name]) => {
          const own = bot.models?.[role]
          const def = s.roles[role]
          const prov = own && s.providers.find(p => p.name === own.provider)
          return (
            <div key={role} className="bm-row">
              <span className="bm-label">{name}</span>
              <ModelPicker kind="chat" allowNone noneLabel={t('跟随设置（{model}）', { model: def?.model || '' })}
                value={own && !own.gone ? own : { provider: '', model: '' }} onChange={(p, m) => save(role, p, m)} />
              {own?.gone && <span className="bm-note">{t('选的服务「{name}」已经删了，现在跟随设置', { name: prov?.title || own.provider })}</span>}
            </div>)
        })}
        {msg && <span className={msg.bad ? 'error-line' : 'muted small'}>{msg.text}</span>}
        <p className="muted small">{t('默认跟随设置。选了的话，这个 Bot 在私聊和群聊里都用它；看图、单价按它算，出错时按设置里的备用模型换。')}</p>
      </div>
    </ListsCtx.Provider>
  )
}
