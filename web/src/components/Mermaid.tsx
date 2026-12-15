import { useEffect, useRef, useState } from 'react'
import { t } from '../i18n'
import { isDark, onThemeChange } from '../theme'
import { openImage } from './Media'
import './chat-tools.css'

// 回复和页面里的 ```mermaid 代码块画成图（Markdown.tsx 交过来；流式输出时不画）。
// - mermaid 很大，第一次遇到图时才加载（单独的分块，不进首屏）。
// - 内容来自模型或网页，当不可信的：securityLevel strict（标签里的 HTML 转义、不能点击跳转、不执行脚本），
//   图里写的配置不能改主题、字体和样式（themeCSS 能 @import 外部网址）；画出来的 SVG 再过一遍，去掉脚本、事件、
//   外部链接和图片、样式里的 url()，不加载任何外部资源。
// - 跟着明暗换主题；能看源码、放大（图片查看器）、下载 SVG；画不出来显示源码和原因。

type Mermaid = typeof import('mermaid').default
let loading: Promise<Mermaid> | null = null
const load = () => (loading ??= import('mermaid').then(m => m.default))

let theme = ''
let seq = 0
let chain: Promise<unknown> = Promise.resolve()   // mermaid.render 不能同时画两张，排队

// 不让图里的配置（%%{init}%% 或开头的 config）改的键
const SECURE = ['secure', 'securityLevel', 'startOnLoad', 'maxTextSize', 'maxEdges', 'suppressErrorRendering',
  'theme', 'themeVariables', 'themeCSS', 'darkMode', 'fontFamily', 'altFontFamily', 'look', 'handDrawnSeed']

function draw(code: string, dark: boolean): Promise<string> {
  const run = async () => {
    const m = await load()
    const want = dark ? 'dark' : 'default'
    if (theme !== want) {
      m.initialize({ startOnLoad: false, securityLevel: 'strict', theme: want, darkMode: dark, secure: SECURE, maxTextSize: 50_000,
        suppressErrorRendering: true, deterministicIds: false })
      theme = want
    }
    const id = `osa-mmd-${++seq}`
    try {
      const { svg } = await m.render(id, code)
      return clean(svg)
    } finally {
      document.getElementById(id)?.remove()      // 出错时 mermaid 可能把临时元素留在页面上
      document.getElementById('d' + id)?.remove()
    }
  }
  const p = chain.then(run, run)
  chain = p.catch(() => {})
  return p
}

const BAD_TAGS = new Set(['script', 'iframe', 'object', 'embed', 'image', 'img', 'audio', 'video', 'link', 'meta', 'animate', 'set'])
// 样式里的 url(...)（#开头的站内引用除外）、image-set(...) 和 @import 一律去掉
const cssClean = (s: string) => s.replace(/@import[^;]*;?/gi, '').replace(/(-webkit-)?image-set\(/gi, 'none(').replace(/url\(\s*(['"]?)(?!#)[^)]*\)/gi, 'none')

// 画出来的 SVG 再过一遍：只留画图要的东西
export function clean(svg: string): string {
  const doc = new DOMParser().parseFromString(`<!doctype html><body>${svg}</body>`, 'text/html')
  const root = doc.body.querySelector('svg')
  if (!root) throw new Error(t('没画出图'))
  for (const el of Array.from(root.querySelectorAll('*'))) {
    if (BAD_TAGS.has(el.localName.toLowerCase())) { el.remove(); continue }
    for (const a of Array.from(el.attributes)) {
      const n = a.name.toLowerCase()
      if (n.startsWith('on')) el.removeAttribute(a.name)
      else if ((n === 'href' || n === 'xlink:href' || n === 'src' || n === 'action' || n === 'formaction') && !a.value.trim().startsWith('#')) el.removeAttribute(a.name)
      else if (n === 'style') el.setAttribute('style', cssClean(a.value))
    }
    if (el.localName === 'style') el.textContent = cssClean(el.textContent || '')
  }
  for (const a of Array.from(root.attributes)) if (a.name.toLowerCase().startsWith('on')) root.removeAttribute(a.name)
  return new XMLSerializer().serializeToString(root)
}

export default function MermaidBlock({ code, source }: { code: string; source: React.ReactNode }) {
  const [dark, setDark] = useState(isDark)
  const [out, setOut] = useState<{ svg?: string; error?: string } | null>(null)
  const [showSrc, setShowSrc] = useState(false)
  const url = useRef('')
  useEffect(() => onThemeChange(() => setDark(isDark())), [])
  useEffect(() => {
    let live = true
    draw(code, dark).then(svg => { if (live) setOut({ svg }) },
      e => { if (live) setOut({ error: String(e?.message || e).split('\n').filter(Boolean).slice(0, 3).join(' ') || t('看不懂这段图的写法') }) })
    return () => { live = false }
  }, [code, dark])
  useEffect(() => () => { if (url.current) URL.revokeObjectURL(url.current) }, [])
  // 画好以后消息变高了：本来在最底下的对话跟着滚到底（Chat.tsx、Thread.tsx 听这个事件）
  useEffect(() => { if (out) window.dispatchEvent(new CustomEvent('osa-grew')) }, [out, showSrc])
  const blob = () => {
    if (url.current) URL.revokeObjectURL(url.current)
    url.current = URL.createObjectURL(new Blob([out!.svg!], { type: 'image/svg+xml' }))
    return url.current
  }
  const zoom = () => openImage({ src: blob(), name: 'diagram.svg' })
  const download = () => {
    const a = document.createElement('a')
    a.href = blob(); a.download = 'diagram.svg'; a.click()
  }
  if (out?.error) return (
    <div className="mmd failed">
      <div className="mmd-err">{t('这张图没画出来：{error}', { error: out.error })}</div>
      {source}
    </div>
  )
  return (
    <div className="mmd">
      <div className="mmd-bar">
        <button className="ghost-btn" onClick={() => setShowSrc(!showSrc)}>{showSrc ? t('看图') : t('源码')}</button>
        {out?.svg && !showSrc && <><button className="ghost-btn" onClick={zoom}>{t('放大')}</button><button className="ghost-btn" onClick={download}>{t('下载')}</button></>}
      </div>
      {showSrc ? source : out?.svg
        ? <div className="mmd-view" onClick={zoom} title={t('点开放大')} dangerouslySetInnerHTML={{ __html: out.svg }} />
        : <div className="mmd-wait">{t('正在画图…')}</div>}
    </div>
  )
}
