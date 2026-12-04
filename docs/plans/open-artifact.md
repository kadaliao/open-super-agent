# 接入 Open Artifact，撤下 Open Agent Docs

2026-12-03 定的：OSA 接入 [Open Artifact](https://github.com/JimLiu/open-artifact)（宝玉做的，Apache-2.0，npm `@open-artifact/cli`），
作为应用市场里**推荐的可选应用**；Open Agent Docs（[oad.md](oad.md)）撤下：新装的不再出现，rn 上的文档搬到 Open Artifact 以后删掉 OAD 的代码。
顺序是“先搭建再撤”。

## 要得到什么

- Bot 能做幻灯片、设计稿、白板、表格、看板、文档、短片（Open Artifact 的 9 种作品），人在页面上改、评论、导出。
- 人在页面上评论、点“发给 Bot”，做这个作品的 Bot 被叫醒处理，和以前 OAD 的评论叫醒一样。
- 在应用市场里一键添加；不加就什么都不多。

## Open Artifact 是怎么跑的

- 每台电脑一个 **daemon**（`open-artifact daemon`），作品是文件夹，页面由 daemon 在 `http://127.0.0.1:<端口>/a/<id>` 提供。
  它**只认本机**：Host 不是它自己的名字回 421，不是本机地址来的请求回 404；一个页面还要用到类型服务器各自的端口和
  `<id>.frame.localhost`，所以没法像 OAD 那样经 osa-server 转发出去。
- 要在别的设备上看，官方的办法是**站点**（`open-artifact-host`）：一个服务器程序，有登录、分享、多人编辑评论。daemon 连上站点
  （`open-artifact remote add`，人在站点上批准），打开“自动发布新建的作品”，作品就有了站点上的地址；站点上的评论回到 daemon，
  daemon 再叫醒做这个作品的会话。
- 宿主（OSA）经 **Harness API** 接 daemon：`open-artifact harness --stdio --harness osa`，stdin/stdout 上收发 JSON-RPC 行。
  `hello` → `session.attach` → `tools.list` / `tools.call`（带 caller，谁调用谁就是作品的主人）；daemon 反过来调 `wake.deliver`。

## 两种模式

```
桌面 App（本机模式）                            服务器（rn，Docker）
osa-server ─stdio─ open-artifact daemon       osa 容器：osa-server ─stdio─ daemon（OPEN_ARTIFACT_HOME 在数据目录下）
   页面：http://127.0.0.1:<端口>/a/<id>                          │ 自动发布
   本机浏览器直接开                            artifacts 容器：站点  https://artifacts.cclsp.top，作品页 https://<id>.oa.cclsp.top
                                                 人在任何设备上登录站点看、改、评论 → 评论经 daemon 回到 OSA
```

## 第 1 步：rn 上的站点（2026-12-04 已完成）

- DNS（Cloudflare，仅 DNS）：`artifacts.cclsp.top`、`*.oa.cclsp.top` → rn。用户定的只用 cclsp.top，所以 `OA_CONTENT_SAME_SITE=true`。
  代价：作品页和站点、OSA 主站同站。OSA 的写请求和 WebSocket 都按 Origin 严格比对主机名，挡得住；挡不住的是往 cclsp.top 写 cookie
  （伪造不了 OSA 的登录，但能塞个坏 cookie 把人踢下线），`page` 类型（自由 HTML）站点拒绝发布。换成单独的域名可以一起解决，等用户定。
- `/opt/osa/docker/compose.yaml` 里的 `artifacts` 服务：镜像 `open-artifact-host:0.21.0`，只开 127.0.0.1:4900（站点）/4901（证书 ask），
  数据 `/opt/osa/artifacts/data`（uid 1000），签名密钥在 `/opt/osa/artifacts/env`（600）。
- 镜像：上游没有发布。第一阶段（npm ci + vite 打编辑器）要 2 GB 以上内存，在 rn 上限 1.4 GB 跑会 OOM，所以在 Mac 上打第一阶段
  （产物是纯 JS 和 wasm，和 CPU 无关），只把产物（约 38 MB）传到 rn 上做第二阶段。
- 证书：rn 的系统 Caddy，`artifacts.cclsp.top` 正常签，`*.oa.cclsp.top` 按需签（`on_demand_tls` 先问 4901/tls-ask）。
  Let's Encrypt 每个注册域名每周 50 张新证书，作品多了要换通配证书（DNS-01，要能改 cclsp.top 的 Cloudflare 令牌）。
- owner 登录链接在 Mac 钥匙串：service `open-artifact (artifacts.cclsp.top)`，account `owner`。

## 第 2 步：OSA 接 daemon

新模块 `artifacts.rs`，挂在应用的一种新连接方式 `builtin` 下（`mcp_hub::serve` 按 `type: builtin` 交给它），
所以添加、停用、删除、状态、我的应用都沿用应用市场那一套。

- **起 daemon**：`open-artifact harness --stdio --harness osa`。程序从 `OSA_ARTIFACT_BIN`、PATH 上的 `open-artifact`（Docker 镜像
  `npm i -g @open-artifact/cli@<版本>`）找，桌面 App 找不到时用 `npx -y @open-artifact/cli@<版本>`（要 Node ≥ 22.18，没有就提示）。
  服务器上 `OPEN_ARTIFACT_HOME=<数据目录>/open-artifact`、`OPEN_ARTIFACT_HOME_WORKSPACE=<数据目录>/open-artifact/artifacts`、
  `OPEN_ARTIFACT_RUNTIME_UPDATE=off`（版本跟着镜像走）；桌面 App 用默认的 `~/.agents/open-artifact`，和用户自己的 Claude Code、Codex 共用一个 daemon。
  桥退出了 3 秒后重起；停用时关 stdin（桥退出，daemon 留着别人用）。
- **hello**：`caps: {agentName: "Bot", tools: "native", wake: {}}`，`profile: {title: "Open Super Agent"}`。
- **会话**：每个 Bot 一个，`session = bot-<id>`、`workspace = <数据目录>/workspace`、`title = Bot 名字`；建 / 改名 / 删 Bot 时跟着
  attach / rename / detach。
- **工具**：`tools.list` 给的 `Artifact`、`ArtifactData`、`ArtifactComments` 原名注册（Worker 全给；对话里给 `Artifact` 和 `ArtifactComments`，
  被评论叫醒时能回复）。调用时 `caller = {session: bot-<id>, workspace}`。
- **怎么写文件**：Bot 的文件工具（`computer_write_file`）写在它的电脑上（rn 是云电脑），而且每次都弹确认，所以不用它。
  `Artifact {action: "publish", url, files}` 能直接写作品的文件（create 的结果里 notes 就这么说），在 skill 的 `rules` 里写明一律这样写。
- **skill**：`skill.get` 的 `prompt`（约 9 KB）在加了应用的 Bot 的工具说明里给；完整版（约 20 KB）用 `use_skill` 读。
  create 的结果带类型自己的说明（docs 约 38 KB）。
- **叫醒**：`wake.deliver` → 按 session 找到 Bot，在它的私聊里叫醒（kind=artifact_comment，提示词是 daemon 给的 text），
  马上回 `delivered`（daemon 只等 30 秒）。
- **链接**：自动发布完成前 `view_url` 是 daemon 的本机地址，服务器上没用；Bot 回复里的本机地址换成站点地址（要先确认站点上的作品 id 和本机一样）。

## 第 3 步：应用市场

- 清单加 `recommended: true`，市场顶上一栏“推荐”，新手引导的推荐应用里也有。
- `osa/catalog/apps/open-artifact.yaml`：`connect: {type: builtin}`，服务器上多一个可填的“站点地址”（填了就在第一次连接时 `remote add` +
  `remote auto on`，批准由人在站点上点）。
- OAD：没有旧数据（`data/docs/oad.db`）的就不起，新装的看不到文档页签；老的照旧。

## 第 4 步：Docker / compose

- `Dockerfile.rust`：`npm i -g @open-artifact/cli@<版本>`（单个包约 71 MB，没有依赖），设上面的环境变量。osa 容器 `mem_limit` 视 daemon 实际占用调。
- 根目录 `compose.yaml`：可选服务 `artifacts`（`profiles: [artifacts]`），附 Caddy 的写法；`docs/docker.md` 写怎么开。

## 第 5 步：rn 切换、撤 OAD

- rn 部署新版，在应用市场加 Open Artifact，连上站点、批准。
- 搬 OAD 里的内容：页面导出 Markdown → Docs 类型导入；任务卡库 → Sheets；改 6 个 Bot 的说明 / 技能 / 例行 / 记忆里指向文档的地方。
- 确认评论叫醒能用以后，删 OAD 的代码（docs.rs、前端文档页签和编辑器、Dockerfile 里的 OAD、桌面 App 带的二进制、备份里的文档），发版。
