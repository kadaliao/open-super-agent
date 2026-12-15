// 输入框里还没发出去的字：每个对话、每个讨论串各留一份，切走、刷新都还在，发出去就清。
// 存在这台设备的 localStorage（osa.draft.<键>）；附件不存（传到一半的文件、预览图存不住）。
// 退出登录时全部清掉，下一个用这台电脑的人看不到。
// 里面像是有密钥的（secretDetect.ts）不存：密钥不该明文留在浏览器里。
import { findSecret } from './secretDetect'

const PREFIX = 'osa.draft.'
const MAX = 100_000   // 再长的就不存了：粘贴超过 8000 字已经变成附件，这么长的只可能是打字机器

// 主对话用对话 id；讨论串用“上级对话:被回复的消息”，讨论串还没建出来（还没人回复）时也能存
export const draftKey = (chatId: number, rootId?: number) => (rootId ? `t${chatId}:${rootId}` : `c${chatId}`)

export function loadDraft(key: string): string {
  try { return localStorage.getItem(PREFIX + key) || '' } catch { return '' }
}

export function saveDraft(key: string, text: string) {
  try {
    if (text.trim() && text.length <= MAX && !findSecret(text)) localStorage.setItem(PREFIX + key, text)
    else localStorage.removeItem(PREFIX + key)
  } catch { /* 无痕窗口、存满了：不存就是了 */ }
}

export function clearDrafts() {
  try {
    const keys: string[] = []
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i)
      if (k?.startsWith(PREFIX)) keys.push(k)
    }
    keys.forEach(k => localStorage.removeItem(k))
  } catch { /* 无痕窗口 */ }
}
