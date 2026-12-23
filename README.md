<h3 align="center">DSH Mobile Server</h3>

<!-- 2026-12-03 移除入群入口与相关说明。 -->
<p align="center">
  <img src="assets/banner.jpg" alt="AI-HUB：手机和平板上的 DeepSeek Harness 会话界面" width="760">
</p>

<p align="center">
  <img alt="license" src="https://img.shields.io/badge/license-MIT-blue?style=flat-square">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=white">
</p>

<p align="center">让手机连回你家里那台电脑。</p>

**中转服务器。** 手机和电脑之间隔着公网，这里是它们的落脚点：转发 HTTP、SSE 与 WebSocket，桌面插件从内网主动建一条出站 WSS 隧道上来。用户的电脑因此不需要公网 IP，也不用在路由器上开端口。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/assets/connection-dark.svg">
    <img src="https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/assets/connection-light.svg" alt="手机 App 经中转或局域网连到你电脑上的 DeepSeek Harness" width="720">
  </picture>
</p>

图上中间那台就是你部署的这个服务。默认它就只把连接对上、把帧转过去：模型怎么选、文件放哪、会话记录存哪儿，都在用户自己那台电脑上。不配环境变量、不开控制台时行为就这一种；打开可选的历史 blob 存储也只是额外存一份密文（不持钥、不解密），见下面的环境变量。

## 功能

### 转发

- HTTP、SSE、WebSocket 三条都转，帧级透传 —— 手机上的进度条就是电脑那边的进度。
- 隧道由电脑这边主动出站建立，双向流量都走这一条连接，内网机器因此能被公网够到。
- 移动端列表用的镜像快照在隧道抖动时兜一下，不至于一断就空白。

### 可选能力

- **中转控制台**：微信登录、激活码、准入模式、主控端与被控端 —— 和转发在同一个二进制里，不用另起一套服务。
- **iOS 离线推送**：由总控负责，中转不配置也不处理。
- **紧急完整包**：插件的 OTA 物料也放在这里下发。

### 运维

- `/healthz` 健康检查，前面挂反代就能接监控。
- 日志轮转模板在部署目录里，路径按你的机器改。

## 部署

前提：root 权限、`curl`、systemd 或 OpenRC。Alpine 基础镜像默认没有 curl，先 `apk add --no-cache curl`（脚本检测到 Alpine 缺 curl 时也会自己装）。

在一台 Linux 服务器上，`root` 跑一次：

```sh
curl -fsSLO https://cdn.jsdelivr.net/gh/WNLUO/dsh-mobile-server@main/server/relay/rust/deploy/install-binary.sh
sh install-binary.sh
```

取脚本也可换 `https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/main/server/relay/rust/deploy/install-binary.sh`。

它下载**已经编好的静态包**（x86_64 / aarch64 都发），先核对 sha256、再真跑一次确认这个包在这台机器上起得来，然后装成 systemd 服务、写好自动更新配置（默认关）。不用装 Rust，不用编译。

包是静态链接的 musl 二进制，Rocky / Debian / Ubuntu / Alpine 共用同一份，不用挑发行版、也不用装运行时依赖。

服务默认监听 `127.0.0.1:18788`，前面配 HTTPS/WSS 反向代理（Caddy 或 Nginx 都行，证书 Let's Encrypt 一类自动签发）。

默认更新源依次试国内镜像、jsDelivr、raw.githubusercontent；清单指向 GitHub Release 而直连不通时，二进制会再试 `GITHUB_MIRROR_PREFIX`（默认 `https://gh-proxy.com/`）。无论走哪条路，sha256 都按清单逐字节核对。

打开自动更新后（`SELF_UPDATE=1`），新版本发布时中转会自己升：下载 → 核对 → 试跑 → 替换 → 重启 → 自检，起不来自动回滚到上一版。要改代码、自己编一份改造版，走仓库里的 `deploy/install.sh`（源码路线，会装 Rust 并编译）。

### Alpine / OpenRC

Alpine 没有 systemd，`install-binary.sh` 会把 `openrc/` 里的 init 脚本、`confd`、`/etc/dsh-relay.env` 与日志轮转装到位并起服务。取脚本时把 `openrc/` 一并取到同目录：

```sh
apk add --no-cache curl
base=https://cdn.jsdelivr.net/gh/WNLUO/dsh-mobile-server@main/server/relay/rust/deploy
mkdir -p openrc
curl -fsSLO "$base/install-binary.sh"
for f in dsh-relay.initd dsh-relay.confd dsh-relay.env dsh-relay-log-rotate; do
    curl -fsSL "$base/openrc/$f" -o "openrc/$f"
done
sh install-binary.sh
```

服务装在 `/etc/init.d/dsh-relay`（开机自启已加），日志按大小切分挂在 `/etc/periodic/daily/` 与 `/etc/periodic/hourly/`。手动查看用 `rc-service dsh-relay status`；运行配置与自动更新开关都在 `/etc/dsh-relay.env`（权限 600）。详细的 OpenRC 说明见 `deploy/openrc/README.md`。

## 环境变量（可选能力）

默认部署（纯转发）一个环境变量都不用配。下面这些是**可选**能力的开关：

- 控制台（微信登录 / 激活码 / 准入）：`PLATFORM_ENABLED=1` 起，其余见 `console/config.rs`。
- 镜像兜底：`MIRROR_CACHE=0` 关（默认开），`MIRROR_FALLBACK_MS` 调阈值。
- **历史 blob 存储**：`BLOB_STORE=1` 开（**默认关**），只存密文——中转不持钥、不解密，取密文按设备凭据摘要放行。容量与过期：单条 `MAX_BLOB_BYTES`（默认 5MB）、每实例 `MAX_BLOB_PER_INSTANCE_BYTES`（默认 64MB）、全局 `MAX_BLOB_TOTAL_BYTES`（默认 512MB，超了按更新时间从旧到新淘汰）、`BLOB_TTL_SECONDS`（默认 7 天，读写时顺手清过期）。
- **iOS 离线推送**：由总控负责，中转没有推送相关配置。
- **隧道注册密钥**：`TUNNEL_REGISTER_SECRET=...`（**默认不设 = 不校验**）。设了之后，每台宿主的插件必须配同一个值（桌面设置里的「注册密钥」，无头部署可用环境变量 `DSH_RELAY_REGISTER_SECRET`），中转在隧道注册时核对，不一致直接拒绝这条隧道。它的作用是防止别人知道你某台机器的实例号后顶掉它的隧道、把发往那台机器的手机请求连凭据头一起截走。**官方与公用中转应当开启校验**，否则隧道可被顶号；自建单机按需。不设则维持原样，任何能连上 `/tunnel` 的客户端都能自报实例号。
- **自动生成注册密钥**：`TUNNEL_SECRET_AUTOGEN=1`（**默认关**）。首次启动且没有 `TUNNEL_REGISTER_SECRET` 时，生成一个随机密钥写进数据目录的 `tunnel-register-secret`（权限 0600），日志会提示；以后重启沿用同一份，宿主填同一个值即可。不开启时行为与以前完全一样。
- **控制台管理员**：`PLATFORM_ADMIN_SUBS` 是逗号分隔的 OIDC sub 白名单，命中即管理员。`PLATFORM_BOOTSTRAP_FIRST_ADMIN=1` 才允许「库里还没有用户时，第一个登录的人自动成为管理员」，**默认关**。首次自建部署要么显式打开这个开关，要么先把自己的人放进 `PLATFORM_ADMIN_SUBS`，否则登录进去不会自动拿到管理权（`/overview`、`/nodes` 只对管理员开放，节点清单里的认领码非管理员看不到）。
- **OTA 发布令牌**：`PLATFORM_OTA_CONTROL_TOKEN=...`。发布插件 OTA 包时用 `Authorization: Bearer <token>` 带上它；不配则发布接口关闭（下载不受影响）。令牌在读取上传包体之前就校验，未授权请求不会占用服务端为最大 32MB 包预留的内存。
- **自更新源**：`SELF_UPDATE_SOURCE`（逗号分隔）只接受 `https://`（本机回环 `127.0.0.1` / `localhost` 可例外，用于调试用的静态目录）。自更新的清单和它声明的二进制地址走同一条链路，明文 `http://` 等于把完整性交给链路上的中间人，因此非 https 的源会被拒绝、记一条错误并跳过。

## 开发与测试

需要 Rust 工具链和 Node.js：

```sh
npm ci
npm ci --prefix server/relay/rust/console
npm run test:relay-core
npm run test:relay
npm run build:relay
npm run test:e2e
```

- `server/relay/`：Rust 中转服务与可选管理控制台。
- `server/relay-core/`：中转与插件共用的协议类型表、Rust 编解码实现及协议说明。

帧类型表以 `server/relay-core/protocol-types.js` 为准。插件内的协议副本需与它保持一致；Rust 对撞测试使用仓库内的 JS 测试实现作为字节级参照。

## 为什么做这个

DeepSeek Harness 跑在家里的电脑上，人出门在外，手机要连回来。麻烦在两头都够不着对方：绝大多数家庭宽带没有公网地址，路由上开端口既不现实也不安全，而手机在外面也没有别的办法找到你那台机器。

所以需要一台有公网地址的机器当落脚点，手机和电脑各自连上它，由它把两边对上。这个中转就是那个落脚点，它做的事刻意压得很窄 —— 对上连接、转发帧，剩下的都留在用户自己那台电脑上。

## 和别的方案比

**现成的内网穿透（frp、ngrok 一类）**：网络能打通，但你要自己维护一套配置，而且它们不认识 App 和插件之间的协议 —— 配对、二维码、设备凭据这些还得另想办法。

**直连 VPN（Tailscale、WireGuard）**：网络层能通，代价是手机上常开 VPN，而且只在你自己的设备之间有效，别人装上 App 也连不到你这台。

**直接把端口暴露到公网**：要公网 IP、要 DDNS、要自己扛 TLS，家用宽带大多拿不到固定地址，安全面也全靠自己盯。

## 配套的客户端

桌面插件与手机 App 都在 <https://github.com/WNLUO/dsh-mobile-plugin>，App 的下载入口和配对步骤见那边的 README。

## 交流与反馈

有问题发邮件到 <admin@wnluo.com> 或 <wnluo2@gmail.com>。用着顺手就给仓库点个 star。

## License

MIT，见 [LICENSE](LICENSE)。
