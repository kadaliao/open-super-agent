# lsp（osa.cclsp.top）上的 Docker 部署

正式服务、演示服务器（demo.cclsp.top）、推送中转（push.cclsp.top）和 Bot 的电脑（Docker 沙盒）都是容器，
由 `/opt/osa/docker/compose.yaml`（就是这里的 `compose.yaml`）管。服务器上只有独立的 `docker-compose`（v2），没有 `docker compose` 插件。

服务器只有 2 GB 内存，Bot 平时用云电脑（Instabox，`/opt/osa/env` 里的 `INSTABOX_API_KEY`），Docker 电脑（`computer` 容器）默认不启动。
要用 Docker 沙盒：`docker-compose up -d computer`，再到网页的 设置 → 电脑 里换过去；不用了 `docker-compose stop computer`。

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
