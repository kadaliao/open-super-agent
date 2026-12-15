// 一眼就能认出的密钥（粘贴、发消息前提醒一下）。宁可漏，不误报：只认带固定前缀、长度对得上的，前后不能挨着字母数字；
// 像示例、占位的（sk-xxxx…、your_token）不算。服务端同一张表在 server/crates/osa/src/secrets.rs（聊天软件里发来的用它认），改的话两边一起改
export type SecretHit = { kind: string; name: string; start: number; end: number }

const KINDS: [RegExp, string, string][] = [
  [/-----BEGIN (?:RSA |EC |DSA |OPENSSH |ENCRYPTED |PGP )?PRIVATE KEY(?: BLOCK)?-----/g, '私钥', 'PRIVATE_KEY'],   // i18n-ignore：显示时再翻
  [/sk-ant-[A-Za-z0-9_-]{32,}/g, 'Anthropic API Key', 'ANTHROPIC_API_KEY'],
  [/sk-or-v1-[a-f0-9]{48,}/g, 'OpenRouter API Key', 'OPENROUTER_API_KEY'],
  [/sk-proj-[A-Za-z0-9_-]{32,}/g, 'OpenAI API Key', 'OPENAI_API_KEY'],
  [/sk-[A-Za-z0-9]{32,}/g, 'API Key', 'API_KEY'],
  [/github_pat_[A-Za-z0-9_]{50,}/g, 'GitHub Token', 'GITHUB_TOKEN'],
  [/gh[pousr]_[A-Za-z0-9]{36,}/g, 'GitHub Token', 'GITHUB_TOKEN'],
  [/glpat-[A-Za-z0-9_-]{20,}/g, 'GitLab Token', 'GITLAB_TOKEN'],
  [/xox[abposr]-[A-Za-z0-9-]{20,}/g, 'Slack Token', 'SLACK_TOKEN'],
  [/AKIA[0-9A-Z]{16}/g, 'AWS Access Key', 'AWS_ACCESS_KEY_ID'],
  [/AIza[0-9A-Za-z_-]{35}/g, 'Google API Key', 'GOOGLE_API_KEY'],
  [/[rs]k_live_[0-9A-Za-z]{24,}/g, 'Stripe Key', 'STRIPE_SECRET_KEY'],
  [/hf_[A-Za-z0-9]{34,}/g, 'Hugging Face Token', 'HF_TOKEN'],
  [/gsk_[A-Za-z0-9]{48,}/g, 'Groq API Key', 'GROQ_API_KEY'],
  [/xai-[A-Za-z0-9]{60,}/g, 'xAI API Key', 'XAI_API_KEY'],
  [/npm_[A-Za-z0-9]{36}/g, 'npm Token', 'NPM_TOKEN'],
  [/(?:ntn|secret)_[A-Za-z0-9]{43,}/g, 'Notion Token', 'NOTION_TOKEN'],
  [/lin_api_[A-Za-z0-9]{40}/g, 'Linear API Key', 'LINEAR_API_KEY'],
  [/SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}/g, 'SendGrid API Key', 'SENDGRID_API_KEY'],
  [/LTAI[A-Za-z0-9]{12,20}/g, '阿里云 AccessKey', 'ALIYUN_ACCESS_KEY_ID'],   // i18n-ignore：显示时再翻
  [/AKID[A-Za-z0-9]{32}/g, '腾讯云 SecretId', 'TENCENT_SECRET_ID'],   // i18n-ignore：显示时再翻
  [/[0-9]{8,10}:AA[A-Za-z0-9_-]{33}/g, 'Telegram Bot Token', 'TELEGRAM_BOT_TOKEN'],
]
const END = /-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----/
const WORD = /[A-Za-z0-9_]/
const FAKE = ['xxxx', '****', '....', 'your', 'example', 'placeholder', 'dummy', '0000000', '1234567', 'abcdefg']   // i18n-ignore：要比对的标记

function placeholder(s: string) {
  const l = s.toLowerCase()
  return FAKE.some(w => l.includes(w)) || new Set(s).size < 10
}

/** 文字里第一个认得出的密钥，没有返回 null */
export function findSecret(text: string): SecretHit | null {
  let best: SecretHit | null = null
  for (const [re, kind, name] of KINDS) {
    re.lastIndex = 0
    for (let m = re.exec(text); m; m = re.exec(text)) {
      const start = m.index
      let end = start + m[0].length
      const before = text[start - 1], after = text[end]
      if ((before && WORD.test(before)) || (after && (WORD.test(after) || after === '-'))) continue
      if (name === 'PRIVATE_KEY') {
        const e = END.exec(text.slice(end))
        end = e ? end + e.index + e[0].length : text.length
      } else if (placeholder(m[0])) continue
      if (!best || start < best.start) best = { kind, name, start, end }
      break
    }
  }
  return best
}
