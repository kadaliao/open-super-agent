// App 自带的连接页：第一次打开时填服务器地址（或者用相机扫电脑上的二维码）；扫到别的服务器的二维码时先确认。
// 第一次连服务器之前先看“AI 和你的数据”说明，同意了才连（不同意就不连）；底下的链接随时能再看说明、隐私政策和帮助
const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args)

const TEXT = {
  zh: {
    sub: '连接你部署的 open-super-agent 服务器',
    scanTitle: '扫码连接（推荐）',
    scan1: '在电脑上打开它的网页，进入 设置 → 手机 App',
    scan2: '用 iPhone 的相机扫屏幕上的二维码，点“在 Open Super Agent 中打开”',
    urlTitle: '或者填地址', urlDesc: '手机要能打开这个地址：局域网 IP、Tailscale 或域名都行。之后在服务器的登录页输入密码。',
    connectBtn: '连接', back: '取消',
    pairTitle: '连接到这台服务器？', pairDesc: '扫到的二维码指向另一台服务器。确认是你自己的服务器再连接。',
    pairOk: '连接', pairNo: '不连接', opening: '正在打开…',
    // 和 Swift 的 AppMenu.swift（noticeText）一样
    noticeTitle: 'AI 和你的数据',
    notice1: '你在这个 App 里发的消息、照片和文件会发到你连接的 Open Super Agent 服务器，由服务器主人设置的 AI 模型（比如 DeepSeek 或 OpenAI）处理并写出回复。我们的演示服务器（demo.cclsp.top）用的是 DeepSeek。',
    notice2: 'App 的开发者收不到你的对话。AI 的回复可能出错或冒犯人：点回复下面的“举报”或者对话顶上的 ⓘ 告诉我们，举报会在 24 小时内处理。',
    noticeAsk: '点“同意”即表示你同意 App 把你发的内容交给你连接的服务器和它用的 AI 服务处理。',
    noticeOk: '同意并继续', noticeNo: '取消', noticeDone: '好',
    noticeHint: '要先同意“AI 和你的数据”说明才能连接服务器。',
    privacy: '隐私政策', support: '帮助', version: '版本 {v}',
  },
  en: {
    sub: 'Connect to your open-super-agent server',
    scanTitle: 'Scan to connect (recommended)',
    scan1: 'On your computer, open its web page and go to Settings → Phone app',
    scan2: 'Scan the QR code with the iPhone Camera and tap “Open in Open Super Agent”',
    urlTitle: 'Or enter the address', urlDesc: 'Your phone needs to reach it: a LAN IP, Tailscale or a domain all work. Then sign in on the server’s login page.',
    connectBtn: 'Connect', back: 'Cancel',
    pairTitle: 'Connect to this server?', pairDesc: 'The QR code points to a different server. Only connect if it’s yours.',
    pairOk: 'Connect', pairNo: 'Don’t connect', opening: 'Opening…',
    noticeTitle: 'AI and your data',
    notice1: 'Messages, photos and files you send in this app go to the Open Super Agent server you connect to. That server has them processed by the AI model its owner set up (for example DeepSeek or OpenAI), which writes the replies. Our demo server (demo.cclsp.top) uses DeepSeek.',
    notice2: 'The developer of this app doesn’t receive your conversations. AI replies can be wrong or offensive: tap Report under a reply, or ⓘ at the top of a chat, to tell us. We review reports within 24 hours.',
    noticeAsk: 'By tapping Agree, you allow the app to send what you share to the server you connect to and the AI service it uses.',
    noticeOk: 'Agree and continue', noticeNo: 'Cancel', noticeDone: 'OK',
    noticeHint: 'You need to agree to “AI and your data” before connecting to a server.',
    privacy: 'Privacy Policy', support: 'Help', version: 'Version {v}',
  },
}

const $ = id => document.getElementById(id)
const SECTIONS = ['connect', 'pair', 'notice', 'opening']
const show = which => {
  SECTIONS.forEach(id => { $(id).hidden = id !== which })
  $('foot').hidden = which === 'opening'
}
const q = new URLSearchParams(location.search)
let state = null
let t = TEXT.en
// 说明是怎么打开的：view 只是看看；connect 是点了“连接”（同意后接着连这个地址）；resume 是扫了码或者要打开上次的服务器（同意后由 App 接着做）
let noticeMode = 'view'
let pendingUrl = ''

async function refresh() {
  state = await invoke('setup_state')
  t = TEXT[state.zh ? 'zh' : 'en']
  document.documentElement.lang = state.zh ? 'zh-CN' : 'en'
  document.querySelectorAll('[data-t]').forEach(el => { el.textContent = t[el.dataset.t] })
  $('ver').textContent = t.version.replace('{v}', state.version || '')
  if (state.url && !$('url').value) $('url').value = state.url
  $('err').hidden = !state.error; $('err').textContent = state.error || ''
  $('back').hidden = !(q.has('switch') && state.url)
  if (!state.notice && (state.pair || (state.url && !q.has('switch') && !state.error))) openNotice('resume')
  else if (state.pair) { $('pairServer').textContent = state.pair; show('pair') }
  else if (state.url && !q.has('switch') && !state.error) show('opening')   // 正在打开上次的服务器，马上就跳走
  else show('connect')
}

function openNotice(mode) {
  noticeMode = mode
  const ask = mode !== 'view'
  $('noticeAsk').hidden = !ask
  $('noticeOk').textContent = ask ? t.noticeOk : t.noticeDone
  $('noticeNo').hidden = !ask
  show('notice')
  window.scrollTo(0, 0)
}

async function connectTo(url) {
  const btn = $('remote').querySelector('button'), err = $('err')
  btn.disabled = true; err.hidden = true
  try { await invoke('choose_remote', { url }) } catch (x) { err.textContent = String(x); err.hidden = false }
  btn.disabled = false
}

$('remote').onsubmit = async e => {
  e.preventDefault()
  $('noticeHint').hidden = true
  if (!state.notice) { pendingUrl = $('url').value; openNotice('connect'); return }
  await connectTo($('url').value)
}
$('back').onclick = () => invoke('cancel_pair')
$('pairOk').onclick = async () => {
  $('pairOk').disabled = true
  try { await invoke('confirm_pair') } catch (x) { $('pairErr').textContent = String(x); $('pairErr').hidden = false }
  $('pairOk').disabled = false
}
$('pairNo').onclick = () => invoke('cancel_pair').then(refresh)

$('noticeOk').onclick = async () => {
  if (noticeMode === 'view') { show(state.pair ? 'pair' : 'connect'); return }
  const mode = noticeMode
  await invoke('accept_notice', { resume: mode === 'resume' })
  state.notice = true
  noticeMode = 'view'
  if (mode === 'connect') { show('connect'); await connectTo(pendingUrl) }
  else show('opening')   // App 接着连扫到的服务器或者打开上次的，连不上会带着错误回到这一页
}
$('noticeNo').onclick = async () => {
  if (noticeMode === 'resume') await invoke('decline_notice')
  noticeMode = 'view'
  show('connect')
  $('noticeHint').hidden = false
}
$('noticePrivacy').onclick = () => invoke('open_page', { which: 'privacy' })
$('lnkPrivacy').onclick = () => invoke('open_page', { which: 'privacy' })
$('lnkSupport').onclick = () => invoke('open_page', { which: 'support' })
$('lnkNotice').onclick = () => openNotice('view')

refresh()
