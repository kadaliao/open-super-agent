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

## 第 2–4 步：OSA 接 daemon、应用市场、Docker（2026-12-04 已完成）

代码在 `server/crates/osa/src/artifacts.rs`，测试 `contract/test_artifacts.py`（要 open-artifact 程序，CI 镜像里装了）。

- **挂在应用下面**：清单 `osa/catalog/apps/open-artifact.yaml`，连接方式 `builtin`（新的，不能写别的连接参数），`recommended: true`。
  `mcp_hub::serve` 遇到 builtin 交给 `artifacts::start`，添加、停用、删除、状态都走应用那一套。演示服务器上和 stdio 一样不让加。
- **起桥**：`open-artifact harness --stdio --harness osa`。程序找 `OSA_ARTIFACT_BIN` → PATH 上的 `open-artifact` → `npx -y @open-artifact/cli@0.21.0`。
  桌面 App 用默认的 `~/.agents/open-artifact`；别的没设 `OPEN_ARTIFACT_HOME` 时用 `<数据目录>/open-artifact`，作品在 `<数据目录>/artifacts`
  （作品不能放在 OPEN_ARTIFACT_HOME 里面，daemon 会拒绝），并关掉自动更新。桥自己退出了会按 5、10、20 秒……重连。
- **会话**：每个 Bot 一个，`session = bot-<id>`、`workspace = <数据目录>/workspace`；建、改名、删 Bot 时跟着 attach / detach。
- **工具**：`open-artifact__Artifact`、`__ArtifactData`、`__ArtifactComments`。Worker 三个都有；对话里只有 ArtifactComments（被叫醒时回复评论）。
  去掉了 `wait`（会把任务卡住十分钟），加了 `more`：Worker 每个工具结果只留 8000 字，而建作品时带的类型说明有几万字（docs 3.7 万），
  超过 7000 字的结果分段存着，Bot 用 `{action: "more", part: n}` 往下读。
- **说明**：`skill.get` 的 prompt（约 9 KB，工具名换成 OSA 的）加在 Worker 的系统提示里，前面是 OSA 自己的规矩：
  Bot 的文件工具写不到作品的文件夹，写文件改用 `Artifact {action: "publish", url, files}`；类型要用 call 动作写的（docs）照类型说的。
- **叫醒**：`wake.deliver` 马上回 `delivered`，排进这个 Bot 的队列，私聊里记一条“[作品消息]”，按 `prompts/artifact_turn.txt` 叫醒。
  这一轮没在评论串里回的，把回复发进去；派了任务的，任务做完把结果发进去。不认得的 session 回 `failed`，消息留在 daemon 的收件箱里，
  挂上会话时交出来。
- **市场**：顶上多一栏“推荐”（`recommended` 的应用），新手引导的推荐应用第一个是它；builtin 的应用不显示“高级设置”。
- **站点**：不做成清单里的字段，用 daemon 自己认的环境变量：osa 服务的环境里设 `OPEN_ARTIFACT_REMOTE=<站点>`、`OPEN_ARTIFACT_PUBLISH=auto`，
  daemon 启动时发起关联，关联地址在 `open-artifact remote status` 和 Bot 下一次工具结果里，人在站点上批准。
- **Docker**：`Dockerfile.rust` 装 `@open-artifact/cli@0.21.0`（和 `artifacts.rs` 的 `VERSION` 一起改）。根目录 `compose.yaml` 有可选服务
  `artifacts`（`--profile artifacts`，从 Open Artifact 源码的 v0.21.0 构建），`.env` 设了 `OA_DOMAIN` 时自带的 Caddy 改用
  `deploy/Caddyfile.artifacts`（按需签证书）。说明在 `docs/docker.md`「Open Artifact 站点」。
- 还没做：服务器上 Bot 拿到的 `view_url` 在发布完成前是 daemon 的本机地址，用户打不开；等 rn 上实测看发布后给的是什么再处理。
  页面替 Bot 调模型（`sample.create`）、把 OSA 的应用借给页面（`mcp.*`）都没接。

## 第 5 步：rn 切换、撤 OAD

- rn 部署新版，在应用市场加 Open Artifact，连上站点、批准。
- 搬 OAD 里的内容：页面导出 Markdown → Docs 类型导入；任务卡库 → Sheets；改 6 个 Bot 的说明 / 技能 / 例行 / 记忆里指向文档的地方。
- 确认评论叫醒能用以后，删 OAD 的代码（docs.rs、前端文档页签和编辑器、Dockerfile 里的 OAD、桌面 App 带的二进制、备份里的文档），发版。
