#!/bin/sh
# 安全修复：服务降权到 dsh-relay 用户，只有 data/ 与 logs/ 归它；自动更新默认关。
# 装一台中转，**不编译**：从更新源取编译好的静态包，校验和过了才装。
#
# 用法（root）：
#   sh install-binary.sh
#   RELAY_UPDATE_SOURCE=https://your-mirror.example/relay-updates sh install-binary.sh
#
# Alpine / OpenRC：把本脚本与同目录的 openrc/ 一起取下来再跑，脚本会装好 init 脚本、
# confd、环境文件与日志轮转（完整取法见 README 的「Alpine / OpenRC」一节）。
#
# 为什么有这个脚本：另一份 install.sh 是「装 Rust → 编译几分钟」的源码路线，
# 给的是要改代码的人。普通部署照那个走等于让用户自己编译，不该有这条路。
#
# 拿到的包是静态链接的 musl 二进制，Rocky / Debian / Ubuntu / Alpine 同一份能跑，
# 不需要装运行时依赖；Alpine 基础镜像默认没有 curl，脚本检测到会自动补。
#
# 刻意不做的：不配 TLS、不改 nginx（上证书的方式太多，猜一种就把别人的机器配歪）；
# 不开控制台（那要微信登录的三件套密钥）。跑完会打印反代片段。
set -eu

APP_DIR=/opt/dsh-relay
SERVICE=dsh-relay
RUN_USER=dsh-relay
PORT=18788
HOST=127.0.0.1
ENV_FILE=/etc/dsh-relay-update.env
OPENRC_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/openrc

# 默认更新源。**与发布流水线烤进二进制的默认源保持一致**
# （`.github/workflows/release-relay.yml` 的 DSH_RELAY_UPDATE_SOURCE）：国内镜像在前，
# jsDelivr 次之（国内可达的 GitHub 仓库 CDN），raw.githubusercontent 兜底。
DEFAULT_SOURCES="https://dsh-hub.wnluo.com/relay-updates,https://cdn.jsdelivr.net/gh/WNLUO/dsh-mobile-server@relay-updates/relay-updates,https://raw.githubusercontent.com/WNLUO/dsh-mobile-server/relay-updates/relay-updates"
# 从 jsDelivr / raw 取到的清单里，二进制地址仍指向 GitHub Release；直连不通时走这个
# 镜像前缀。只换下载地址，清单里的 sha256 照旧逐字节核对。
GITHUB_MIRROR_PREFIX=${GITHUB_MIRROR_PREFIX:-https://gh-proxy.com/}

say() { printf '\033[1;36m==> %s\033[0m\n' "$*"; }
die() { printf '\033[1;31m错误：%s\033[0m\n' "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || die "请用 root 运行（要写 $APP_DIR 与服务单元）"

# Alpine 基础镜像默认没有 curl，第一步就会卡住；检测到就自动补上。
if ! command -v curl >/dev/null 2>&1 && [ -f /etc/alpine-release ]; then
    say "Alpine 缺少 curl，先 apk add --no-cache curl"
    command -v apk >/dev/null 2>&1 && apk add --no-cache curl \
        || die "装 curl 失败；手动执行 apk add --no-cache curl 后重跑"
fi
command -v curl >/dev/null 2>&1 || die "要 curl（下载清单与二进制）；Alpine 上执行 apk add --no-cache curl"

if command -v systemctl >/dev/null 2>&1; then
    INIT=systemd
elif command -v rc-service >/dev/null 2>&1 && command -v rc-update >/dev/null 2>&1; then
    INIT=openrc
    for f in dsh-relay.initd dsh-relay.confd dsh-relay.env dsh-relay-log-rotate; do
        [ -f "$OPENRC_DIR/$f" ] || die "OpenRC 需要同目录的 openrc/$f；按 README「Alpine / OpenRC」一节把 openrc/ 一起取下来再跑"
    done
else
    die "没找到 systemd 或 OpenRC（Alpine 上执行 apk add --no-cache openrc）"
fi

# 服务不跑 root：端口由同机 nginx 反代到 127.0.0.1，进程自己不需要特权。
if ! id -u "$RUN_USER" >/dev/null 2>&1; then
    say "创建系统用户 $RUN_USER"
    if command -v useradd >/dev/null 2>&1; then
        useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "$RUN_USER"
    else
        # BusyBox 的 adduser -S 不自动建同名组，先建组，否则后面的 chown 会失败。
        grep -q "^$RUN_USER:" /etc/group || addgroup -S "$RUN_USER"
        adduser -S -D -H -G "$RUN_USER" -s /sbin/nologin "$RUN_USER"
    fi
fi

# ── 架构 ───────────────────────────────────────────────────────
case "$(uname -m)" in
    x86_64 | amd64) ARCH=x86_64 ;;
    aarch64 | arm64) ARCH=aarch64 ;;
    *) die "没有 $(uname -m) 的预编译包（只发布 x86_64 与 aarch64）。可以改用源码编译的 install.sh" ;;
esac
say "这台是 $ARCH"

# ── sha256 工具（coreutils / perl / openssl 三选一）────────────
if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256_of() { shasum -a 256 "$1" | cut -d' ' -f1; }
elif command -v openssl >/dev/null 2>&1; then
    sha256_of() { openssl dgst -sha256 "$1" | sed 's/.*= //'; }
else
    die "找不到 sha256 工具（sha256sum / shasum / openssl 都没有）"
fi

# ── 取清单：按顺序试每个源 ─────────────────────────────────────
SOURCES=${RELAY_UPDATE_SOURCE:-$DEFAULT_SOURCES}
TMP=$(mktemp -d /tmp/dsh-relay-install-XXXXXX)
trap 'rm -rf "$TMP"' EXIT INT TERM

MANIFEST=""
for src in $(printf '%s' "$SOURCES" | tr ',' ' '); do
    url="${src%/}/latest.json"
    if curl -fsS --max-time 20 "$url" -o "$TMP/latest.json" 2>/dev/null; then
        say "拿到清单：$url"
        MANIFEST="$TMP/latest.json"
        break
    fi
    echo "  取不到 $url，换下一个源" >&2
done
[ -n "$MANIFEST" ] || die "所有更新源都取不到 latest.json（试过：$SOURCES）"

# 只取本架构那一条。清单是同一份脚本生成的紧凑格式，用 pattern 抽而不是靠行号，
# 加个字段不至于把解析搞坏。
entry=$(tr -d '\n' <"$MANIFEST" | grep -o "\"$ARCH\":{[^}]*}" | head -1 || true)
[ -n "$entry" ] || die "清单里没有 $ARCH 这个架构的包"
VERSION=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$MANIFEST" | head -1)
# 冒号后面的空白可有可无：紧凑格式和手工写的多行格式都要认。
URL=$(printf '%s' "$entry" | sed -n 's/.*"url"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')
SHA=$(printf '%s' "$entry" | sed -n 's/.*"sha256"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')
[ -n "$VERSION" ] && [ -n "$URL" ] && [ -n "$SHA" ] || die "清单里的版本 / 地址 / 校验和少了一样"

say "下载 dsh-relay $VERSION（$ARCH）"
if ! curl -fL --max-time 900 --progress-bar "$URL" -o "$TMP/dsh-relay"; then
    case "$URL" in
        https://github.com/*)
            MIRROR_URL="${GITHUB_MIRROR_PREFIX%/}/$URL"
            say "直连 Release 失败，换镜像：$MIRROR_URL"
            curl -fL --max-time 900 --progress-bar "$MIRROR_URL" -o "$TMP/dsh-relay" \
                || die "下载失败：$URL（镜像 $MIRROR_URL 也取不到）"
            ;;
        *) die "下载失败：$URL" ;;
    esac
fi
chmod 755 "$TMP/dsh-relay"

say "核对校验和"
actual=$(sha256_of "$TMP/dsh-relay")
if [ "$actual" != "$SHA" ]; then
    die "校验失败，什么都没装（期望 $SHA，实际 $actual）"
fi
echo "  $actual"

# 换上去之前先真的跑一次：架构不对、缺动态库、包是坏的，都在这里暴露，
# 而不是等装完起不来。判据同时是「能跑」和「自报的版本对得上」。
say "试跑"
reported=$("$TMP/dsh-relay" --version 2>&1) || die "这个包在这台机器上跑不起来：$(printf '%s' "$reported" | head -1)"
reported=$(printf '%s' "$reported" | head -1)
printf '%s' "$reported" | grep -q "$VERSION" || die "自报版本对不上（期望 $VERSION，输出：$reported）"
echo "  $reported"

# ── 装 ────────────────────────────────────────────────────────
install -d "$APP_DIR"/logs "$APP_DIR"/data "$APP_DIR"/deploy
# 只把运行时要写的地方交给它。二进制与 deploy/ 仍是 root 所有：
# 降权后的进程改不动自己的程序和发布件。
chown -R "$RUN_USER":"$RUN_USER" "$APP_DIR"/logs "$APP_DIR"/data
chmod 750 "$APP_DIR"/logs "$APP_DIR"/data
if [ -f "$APP_DIR/dsh-relay" ]; then
    say "已经有装过的版本，先停服务再覆盖（运行中覆盖会撞 Text file busy）"
    if [ "$INIT" = systemd ]; then
        systemctl stop "$SERVICE" 2>/dev/null || true
    else
        rc-service "$SERVICE" stop 2>/dev/null || true
    fi
fi
install -m 0755 "$TMP/dsh-relay" "$APP_DIR/dsh-relay"

if [ "$INIT" = openrc ]; then
    say "安装 OpenRC 服务与日志轮转"
    install -m 0755 "$OPENRC_DIR/dsh-relay.initd" "/etc/init.d/$SERVICE"
    install -m 0644 "$OPENRC_DIR/dsh-relay.confd" "/etc/conf.d/$SERVICE"
    if [ ! -f /etc/dsh-relay.env ]; then
        umask 077
        sed "s#^SELF_UPDATE_SOURCE=.*#SELF_UPDATE_SOURCE=$SOURCES#" "$OPENRC_DIR/dsh-relay.env" >/etc/dsh-relay.env
        say "已写 /etc/dsh-relay.env（自动更新默认关）"
    else
        say "保留已有的 /etc/dsh-relay.env"
    fi
    install -m 0755 "$OPENRC_DIR/dsh-relay-log-rotate" /etc/periodic/daily/dsh-relay-log-rotate
    ln -sf /etc/periodic/daily/dsh-relay-log-rotate /etc/periodic/hourly/dsh-relay-log-rotate
    rc-update add "$SERVICE" default >/dev/null 2>&1 || true
    rc-service "$SERVICE" restart
else
    install -m 0755 "$(dirname "$0")/logrotate.d-dsh-relay" "$APP_DIR/deploy/logrotate.d-dsh-relay" 2>/dev/null || true

    # 自动更新默认关：服务以非 root 运行，换二进制要写 $APP_DIR，而那里归 root。
    # 要开由部署方显式决定，并自己安排二进制目录的写权限。
    # 单独一个 env 文件、已经存在就不动 —— 重装不能把用户改过的源冲掉
    # （这条是 install.sh 那边踩出来的：整份重写单元文件会把 PLATFORM_* 全部抹掉）。
    if [ ! -f "$ENV_FILE" ]; then
        umask 077
        cat >"$ENV_FILE" <<ENV
# 自动更新默认关。要开改成 SELF_UPDATE=1，并确保 $APP_DIR 对 $RUN_USER 可写。
SELF_UPDATE=0
# 更新源，按顺序试。换成你自己的静态目录（下面要能取到 latest.json）。
SELF_UPDATE_SOURCE=$SOURCES
ENV
        say "已写 $ENV_FILE（自动更新默认关）"
    else
        say "保留已有的 $ENV_FILE"
    fi

    # 已有的单元文件不归我们改。缺了 env 引用或还在 root 跑，都说出来，
    # 别让人以为改动已经生效。
    if [ -f "/etc/systemd/system/$SERVICE.service" ]; then
        if ! grep -q "$ENV_FILE" "/etc/systemd/system/$SERVICE.service"; then
            say "注意：现有单元没引用 $ENV_FILE，自动更新不会生效"
            echo "  在 [Service] 里加一行 EnvironmentFile=-$ENV_FILE，再 systemctl daemon-reload" >&2
        fi
        if ! grep -q "^User=" "/etc/systemd/system/$SERVICE.service"; then
            say "注意：现有单元没设 User=，服务仍以 root 运行"
            echo "  在 [Service] 里加 User=$RUN_USER 与 Group=$RUN_USER，再 systemctl daemon-reload" >&2
        fi
    fi

    if [ ! -f "/etc/systemd/system/$SERVICE.service" ]; then
        cat >"/etc/systemd/system/$SERVICE.service" <<UNIT
[Unit]
Description=DSH Mobile relay (Rust, pure forwarding behind nginx)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$RUN_USER
Group=$RUN_USER
WorkingDirectory=$APP_DIR
Environment=HOST=$HOST
Environment=PORT=$PORT
EnvironmentFile=-$ENV_FILE
EnvironmentFile=-/etc/dsh-relay-console.env
ExecStart=$APP_DIR/dsh-relay
Restart=always
RestartSec=3
LimitNOFILE=65535
StandardOutput=append:$APP_DIR/logs/relay.log
StandardError=append:$APP_DIR/logs/relay.log

[Install]
WantedBy=multi-user.target
UNIT
        systemctl daemon-reload
    fi
    systemctl enable "$SERVICE" >/dev/null 2>&1 || true
    systemctl restart "$SERVICE"
fi
sleep 2

if curl -fsS -m 5 "http://$HOST:$PORT/healthz" >/dev/null 2>&1; then
    say "起来了：http://$HOST:$PORT/healthz 回 ok（版本 $VERSION）"
else
    if [ "$INIT" = systemd ]; then
        die "服务没应答。看日志：journalctl -u $SERVICE -n 50（或 $APP_DIR/logs/relay.log）"
    else
        die "服务没应答。看日志：rc-service $SERVICE status、tail -n 50 $APP_DIR/logs/relay.log"
    fi
fi

cat <<EOF

中转已经在 $HOST:$PORT 上跑着了，版本 $VERSION。还差最后一步：

  **把公网域名反代到 $HOST:$PORT**，而且必须是 https（App 的公网连接只认 https/wss）。
  nginx 最简写法：

    location / {
        proxy_pass http://$HOST:$PORT;
        proxy_http_version 1.1;
        proxy_set_header Upgrade \$http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host \$host;
        proxy_set_header X-Real-IP \$remote_addr;
    }

  然后 curl https://your-domain.example/healthz 应当回 ok，
  宿主的插件里把中转地址填成那个域名，手机扫码即可。

日志：$APP_DIR/logs/relay.log
二进制：$APP_DIR/dsh-relay
EOF

if [ "$INIT" = openrc ]; then
    cat <<EOF

服务：OpenRC（/etc/init.d/$SERVICE，rc-service $SERVICE status）。
日志轮转：/etc/periodic/daily/dsh-relay-log-rotate（hourly 也挂了符号链接）。
自动更新：默认关（/etc/dsh-relay.env 里 SELF_UPDATE=0）。要开自己改成 1；服务以 $RUN_USER 运行，换二进制需要写 $APP_DIR，权限自己安排。
要开中转控制台（运营台）：把 PLATFORM_* 写进 /etc/dsh-relay.env（权限 600），再 rc-service $SERVICE restart。
EOF
else
    cat <<EOF

自动更新：默认关（$ENV_FILE 里 SELF_UPDATE=0）。要开自己改成 1；服务以 $RUN_USER 运行，换二进制需要写 $APP_DIR，权限自己安排。
          开了以后每 24 小时查一次，源在 $ENV_FILE 里，起不来会自动回滚到上一版。
          运行用户：$RUN_USER（只有 data/ 与 logs/ 归它）
要开中转控制台（运营台）：把 PLATFORM_* 写进 /etc/dsh-relay-console.env（权限 600），再 systemctl restart $SERVICE。
EOF
fi
