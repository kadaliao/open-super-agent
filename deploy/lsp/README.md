# lsp（osa.cclsp.top）上的 Docker 部署

正式服务、演示服务器（demo.cclsp.top）、推送中转（push.cclsp.top）和 Bot 的电脑（Docker 沙盒）都是容器，
由 `/opt/osa/docker/compose.yaml`（就是这里的 `compose.yaml`）管。服务器上只有独立的 `docker-compose`（v2），没有 `docker compose` 插件。

以前 Bot 用云电脑（Instabox），Docker 电脑（`computer` 容器）默认不启动。2026-12-04 起云电脑是应用市场里的应用，rn 上没加（那边的 Instabox 已经不用了），
所以部署这一版以后 Bot 用的是 Docker 沙盒：服务器上还没有 `osa-computer` 镜像，先 `docker-compose build computer`（或者在 Mac 上构建好再 `docker save | ssh rn docker load`），
再 `docker-compose up -d computer`，不然 Bot 没有电脑可用。Chrome 开着时这个容器要占几百 MB 到 1 GB 内存。不用了 `docker-compose stop computer`。

| 目录 | 内容 |
|---|---|
| `/opt/osa/docker/` | `compose.yaml`、`make-config.sh`、生成的 `config.server.yaml`、`src/`（要部署的代码，构建用） |
| `/opt/osa/app/data`、`/opt/osa/env` | 正式服务的数据和环境变量（原地挂进容器，路径不变） |
| `/root/.config/mcp-email-server` | Gmail 应用自己的数据 |
| `/opt/osa/demo/`、`/opt/osa/relay/` | 演示服务器、推送中转的数据和环境变量 |

## 部署新版本

服务器内存和磁盘都小，不在上面编译：在别的机器上打好镜像传过去（约 120 MB，解开约 370 MB；`docker load` 前先看 `df -h /`）。
两个 compose 文件要一起用，`compose.rust.yaml` 指定 `open-super-agent:rust` 镜像。

```bash
# 在 Mac 上
docker build --platform linux/amd64 -f Dockerfile.rust -t open-super-agent:rust .
ssh lsp docker tag open-super-agent:rust open-super-agent:rust-prev    # 留着回退用
docker save open-super-agent:rust | gzip | ssh lsp 'gunzip | docker load'
# config.yaml 改过的话，把代码传过去，在服务器上跑一遍 make-config.sh（它从 src/config.yaml 生成配置）：
git archive HEAD | ssh lsp 'rm -rf /opt/osa/docker/src.new && mkdir /opt/osa/docker/src.new && tar xf - -C /opt/osa/docker/src.new'
ssh lsp 'cd /opt/osa/docker && rm -rf src.prev && mv src src.prev && mv src.new src && sh make-config.sh'

# 在服务器上：先用 sqlite 的 backup 存一份数据库快照，看看有没有正在跑的任务，再换
cd /opt/osa/docker && docker-compose -f compose.yaml -f compose.rust.yaml up -d
```

回退：`docker tag open-super-agent:rust-prev open-super-agent:rust`，再 `up -d` 一次。

## Open Artifact 站点（artifacts.cclsp.top）

`compose.yaml` 里的 `artifacts` 服务，设计和来由见 [docs/plans/open-artifact.md](../../docs/plans/open-artifact.md)。
DNS 在 Cloudflare（仅 DNS）：`artifacts.cclsp.top`、`*.oa.cclsp.top` 指向服务器。Caddy 的写法在 `artifacts.Caddyfile`，
追加到 `/etc/caddy/Caddyfile` 末尾。

作品页用一张通配证书 `*.oa.cclsp.top`（DNS-01，2026-12-04 起）。按需给每个作品签一张会用完 cclsp.top 每周 50 张的
新证书额度（osa、push、demo 也算在里面）。要做的（rn 上都做过了）：

- Caddy 带上 Cloudflare DNS 插件：`caddy add-package github.com/caddy-dns/cloudflare`（换掉 /usr/bin/caddy，版本不变），
  `apt-mark hold caddy`，免得 apt 升级换回没插件的版本（之后升级 Caddy 用 `caddy upgrade`）。原来的程序备份在
  `/usr/local/sbin/caddy-2.11.9-pkg.bak`。
- Cloudflare 令牌：Zone · DNS · Edit 和 Zone · Zone · Read，只给 cclsp.top，只允许服务器的 IP（kadaliao@gmail.com 账号里叫
  “rn caddy wildcard cert (cclsp.top DNS)”）。放在 `/etc/caddy/cloudflare.env`（`CF_API_TOKEN=…`，root 600）。
- `/etc/systemd/system/caddy.service.d/cloudflare.conf`：`EnvironmentFile=/etc/caddy/cloudflare.env`，并且把 ExecStart 换成
  不带 `--environ` 的（那个参数会把全部环境变量连令牌打进日志）。

改完 `caddy validate`（要先载入令牌：`set -a; . /etc/caddy/cloudflare.env; set +a`）、`systemctl daemon-reload`、
`systemctl restart caddy`（换了程序要 restart，只改配置 `reload` 就行）。全局块里的 `on_demand_tls` 现在用不上，留着无妨。

上游没有发布镜像。第一阶段（npm ci + 打编辑器）要 2 GB 以上内存，服务器上会 OOM，在 Mac 上打（产物和 CPU 无关），第二阶段在服务器上：

```bash
V=0.21.0
git clone --depth 1 --branch v$V https://github.com/JimLiu/open-artifact.git oa && mkdir b && cd oa
cp -r package.json package-lock.json tsconfig.json packages scripts artifact-types LICENSE NOTICE ../b/
mkdir -p ../b/plugins/dsh ../b/deploy/docker && cp plugins/dsh/package.json ../b/plugins/dsh/ && cp deploy/docker/stage.sh ../b/deploy/docker/
cd ../b && npm ci && node scripts/build.mjs --only support && node scripts/build.mjs --only editors && node scripts/build.mjs --only frame
sh deploy/docker/stage.sh "$PWD/out" && (cd out && npm ci --omit=dev --omit=optional --workspace @open-artifact/host) && cp LICENSE NOTICE out/
# 上游 Dockerfile 的最后一段（FROM ${NODE_IMAGE} 起），COPY --from=build /out/ 换成 COPY out/
(echo 'ARG NODE_IMAGE=node:22.23.5-bookworm-slim'; sed -n '/^FROM \${NODE_IMAGE}$/,$p' ../oa/Dockerfile | sed 's#^COPY --from=build /out/ /app/#COPY out/ /app/#') > Dockerfile.final
tar czf host.tgz out Dockerfile.final && scp host.tgz rn:/tmp/
ssh rn 'rm -rf /tmp/oa-host && mkdir /tmp/oa-host && tar xzf /tmp/host.tgz -C /tmp/oa-host && cd /tmp/oa-host && docker build -f Dockerfile.final -t open-artifact-host:'$V' . && rm -rf /tmp/oa-host /tmp/host.tgz'
```

改 `compose.yaml` 里的镜像版本，`docker-compose -f compose.yaml -f compose.rust.yaml up -d artifacts`。
数据在 `/opt/osa/artifacts/data`（备份它；签名密钥 `/opt/osa/artifacts/env` 也要留着，换了以后发出去的链接都失效）。

owner 登录：`docker exec osa-artifacts-1 node packages/host/src/node/main.ts owner-key` 生成新的登录链接（旧的作废），
存在 Mac 钥匙串 service `open-artifact (artifacts.cclsp.top)`、account `owner`。别把它打印到日志或聊天里。
