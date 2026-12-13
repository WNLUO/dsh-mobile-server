// 2026-12-13：新增公用中转按设备限流与连接治理配置（PUBLIC_RELAY_*，默认关，现网行为不变）。
// 2026-12-12：新增 QUIC 旁挂试点开关（QUIC_PILOT / QUIC_CERT_PATH，默认关）。
// 2026-12-08：新增 TUNNEL_SECRET_AUTOGEN（默认关）：无配置时生成注册密钥写进数据目录（0600）。
// 2026-12-08：主控回包能改本机准入，主控地址只认 https 或回环，明文公网地址不落地。
//! 环境变量配置：隧道宿主45秒先判死，中转默认60秒清理未响应连接。
//!
//! 对齐 Node 版 `lib/config.js`：所有可调项都走「越界直接报错、不 clamp」。一个手滑的
//! 0 或负值若被静默接受，表现是限额「关掉」而不是「设错」（例如 MAX_PENDING=0 会让全部
//! 手机请求 429），启动即失败才留得下现场。

use std::env;
use std::path::{Path, PathBuf};

/// 主控地址能不能落地：只认 https，或 http 但指向本机回环。
///
/// 被控端每几分钟向主控报到一次，并**无条件把 200 回包里的 `admissionMode` 写进本机**。
/// 主控地址若是明文公网 HTTP，路径上任何人都能回一个 `{"admissionMode":"open"}` 把这台
/// 中转的准入改成全开，再从面板上锁死本地配置——所以明文只留回环（本机/容器内自建主控，
/// 没有中间人），其余必须 https。老部署里用公网明文主控的，这次起不再落地：宁可不上报，
/// 也不能把准入开关交出去。
///
/// 不引 URL 解析依赖：只取 scheme 与 authority，其余交给标准库的 `IpAddr`。
pub fn master_url_is_secure(raw: &str) -> bool {
    let mut parts = raw.splitn(2, "://");
    let scheme = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = match parts.next() {
        Some(rest) if !rest.is_empty() => rest,
        _ => return false,
    };
    if scheme == "https" {
        return true;
    }
    if scheme != "http" {
        return false;
    }
    let authority = rest.split(|c| c == '/' || c == '?' || c == '#').next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(inner) = hostport.strip_prefix('[') {
        // `[::1]:8700`：方括号里是 IPv6 字面量。
        inner.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 自动生成的注册密钥文件名。权限 0600，只给本机部署方读。
const REGISTER_SECRET_FILE: &str = "tunnel-register-secret";

/// 本轮启动自动生成（或复用）密钥文件时返回它，主进程据此打一行日志。
pub struct GeneratedRegisterSecret {
    pub path: PathBuf,
    /// true = 这次新生成；false = 沿用上次生成的那份。
    pub created: bool,
}

/// `TUNNEL_SECRET_AUTOGEN=1` 才自动生成；默认关，保持现有部署「不配就不校验」。
fn autogen_enabled() -> bool {
    matches!(
        env::var("TUNNEL_SECRET_AUTOGEN").unwrap_or_default().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// 决定本次启动实际使用的注册密钥。
///
/// - 配了 `TUNNEL_REGISTER_SECRET`：用它，自动生成不参与。
/// - 没配且开了 `TUNNEL_SECRET_AUTOGEN`：读数据目录里的密钥文件，没有就生成一个
///   写进去（0600）——重启后沿用同一份，宿主不用跟着改。
/// - 其余情况 `None`：不校验，行为与以前完全一样。
pub fn resolve_register_secret(
    configured: Option<String>,
    data_dir: &Path,
) -> Result<(Option<String>, Option<GeneratedRegisterSecret>), String> {
    if configured.is_some() {
        return Ok((configured, None));
    }
    if !autogen_enabled() {
        return Ok((None, None));
    }
    let path = data_dir.join(REGISTER_SECRET_FILE);
    let (secret, created) = read_or_create_register_secret(&path)?;
    Ok((Some(secret), Some(GeneratedRegisterSecret { path, created })))
}

fn read_or_create_register_secret(path: &Path) -> Result<(String, bool), String> {
    if let Ok(text) = std::fs::read_to_string(path) {
        let secret = text.trim();
        if !secret.is_empty() {
            return Ok((secret.to_string(), false));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建注册密钥目录失败 {}: {error}", parent.display()))?;
        }
    }
    let secret = random_secret();
    write_register_secret(path, &secret)?;
    Ok((secret, true))
}

/// 32 字节随机数的十六进制：手抄不会看错大小写，也不会撞上查询串里要转义的字符。
fn random_secret() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn write_register_secret(path: &Path, secret: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("写注册密钥失败 {}: {error}", path.display()))?;
    writeln!(file, "{secret}")
        .map_err(|error| format!("写注册密钥失败 {}: {error}", path.display()))?;
    // 文件已存在时 `mode` 不生效，显式再收一次权限。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 默认更新源：官方预编译包在**编译时**烤进去的那组地址。
///
/// 由发布流水线用 `DSH_RELAY_UPDATE_SOURCE`（逗号分隔）注入；自己 `cargo build` 出来的
/// 二进制没有这一项，于是维持原来「必须显式指定」的规矩——要拦的正是那个场景：谁 fork
/// 了一份自己编，一开自动更新就会被换成**官方**二进制。
///
/// 早先这里写死过一个具体域名，对源码部署是错的：谁把 `SELF_UPDATE` 打开又没改源，
/// 他那台中转就会去别人的机器拉二进制、校验通过、替换掉自己。现在仍然是「源码编的
/// 没有默认」，只给从我们发布的包里装的人一个开箱可用的源。
///
/// 默认源里 GitHub 排在国内镜像后面：`github.com` 在国内服务器上连不通、Release 资产
/// 下不下来，只有前面那个挂了才轮到它；详见 `selfupdate` 模块头部。
const BUILT_IN_SOURCES: Option<&str> = option_env!("DSH_RELAY_UPDATE_SOURCE");

/// 查新间隔：下限一天，上限一周。
const MIN_UPDATE_INTERVAL: i64 = 86_400;
const MAX_UPDATE_INTERVAL: i64 = 7 * 86_400;

/// 把逗号分隔的地址串拆成列表：去空白、去尾斜杠、丢空项。
///
/// 顺序就是尝试顺序，不重排——国内与海外谁先，只有部署方知道。
fn split_sources(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|part| part.trim().trim_end_matches('/').to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// 烤进二进制的那组默认源；源码编译时为空。
pub fn built_in_sources() -> Vec<String> {
    split_sources(BUILT_IN_SOURCES.unwrap_or_default())
}

/// 查新间隔：越界**直接报错**，不 clamp。
///
/// 早先它是 `positive_int(..., 86_400)` 后面再挂一个 `.max(86_400)`：写 21600（6 小时）
/// 会被静默抬成一天，配置看着生效、实际不是那个数。本项目其余可调项全是「越界即失败」，
/// 这里没有理由例外。
fn update_interval_seconds() -> Result<u64, String> {
    match env::var("SELF_UPDATE_INTERVAL_SECONDS") {
        Ok(raw) => parse_update_interval(Some(&raw)),
        Err(_) => parse_update_interval(None),
    }
}

/// 纯函数那半：单测直接钉它，不碰环境变量（并行测试里改 env 会互相踩）。
fn parse_update_interval(raw: Option<&str>) -> Result<u64, String> {
    let raw = match raw.map(str::trim) {
        Some("") | None => return Ok(MIN_UPDATE_INTERVAL as u64),
        Some(raw) => raw,
    };
    let range = format!(
        "SELF_UPDATE_INTERVAL_SECONDS 必须是 {MIN_UPDATE_INTERVAL}..={MAX_UPDATE_INTERVAL} \
         之间的整数（秒；下限一天）"
    );
    let value: i64 = raw.parse().map_err(|_| range.clone())?;
    if value < MIN_UPDATE_INTERVAL || value > MAX_UPDATE_INTERVAL {
        return Err(range);
    }
    Ok(value as u64)
}

/// 一次能收多少、等多久。全部是可调项，含义与 Node 版一一对应。
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub trusted_proxy_cidrs: Vec<crate::headers::ProxyCidr>,

    pub max_frame_bytes: usize,
    pub max_body_bytes: usize,
    pub max_pending: usize,
    pub max_sse_connections: usize,
    /// 同一台设备最多同时占几条 SSE。
    ///
    /// 它和 `max_sse_connections` 是两道不同的闸：那个管「一台宿主电脑总共开多少条」，
    /// 这个管「其中一台手机能占几条」。只有总量那道闸时，一台陷在重连风暴里的设备会把
    /// 所有人的名额吃光，其余手机一起 429。超了不是拒绝，而是把它自己最早那条顶掉。
    pub max_sse_per_device: usize,
    pub max_ws_connections: usize,
    pub max_ws_message_bytes: usize,
    pub max_ws_queue_bytes: usize,

    pub ws_heartbeat_ms: u64,
    pub ws_pong_timeout_ms: u64,
    pub tunnel_heartbeat_ms: u64,
    pub tunnel_pong_timeout_ms: u64,
    /// 隧道连上后多久必须自报家门（毫秒；`UNREGISTERED_TIMEOUT_MS`，默认 5 秒）。
    ///
    /// 只收「连上后一直不说话」的连接：宿主自己的注册超时是 8 秒，正常连接远到不了这道闸。
    /// 这类空连接白占 fd 与每连接约 150KB 的内存（美国那台实测占全部隧道的三分之一），
    /// 所以默认从 12 秒压到 5 秒，让设备量上来时槽位周转更快；仍留了宿主 8 秒超时内的余量。
    pub unregistered_timeout_ms: u64,

    pub upstream_header_timeout_ms: u64,
    pub debug_sse: bool,
    /// 每分钟按实例打一行「收到多少 sync 帧、多大」（`DEBUG_SYNC_STATS=1`，默认关）。
    ///
    /// 纯转发节点（`MIRROR_CACHE=0`）收下的镜像正文解析完就丢，日志里一个字都不留——
    /// 于是「宿主还在推整份」和「宿主已经改成只推摘要」在日志上长得一模一样，只能靠网卡
    /// 入向去猜。开着它就能看见谁还在推、推多大，是这条优化唯一可核的抓手。
    pub debug_sync_stats: bool,

    /// 宿主离线时用最后一份镜像兜底（`MIRROR_CACHE`，**默认开**）。
    ///
    /// 开着的时候这台中转会**存着**宿主推上来的会话清单与工作区，并在宿主那条隧道不在
    /// 时回给手机（标成 stale）。纯转发那句承诺只对 `MIRROR_CACHE=0` 的部署成立：包了
    /// 公共域名、又不想让中转进程持有会话内容的，关掉它即可，转发本身一个字都不变。
    ///
    /// **这个开关两头都管**（2026-10-28 起）：关掉之后连正文都不再落了，只留每台的凭据
    /// 摘要（几十字节），因为镜像读的鉴权还要用那张表。以前只关读、存照旧，纯转发
    /// 节点每天白接白解析一份永远不会被读到的镜像。
    pub mirror_cache: bool,
    /// 宿主这么久还没回头就先给缓存（毫秒；**0 = 只关弱网计时兜底**，上游 5xx 仍可用镜像）。
    ///
    /// 弱网下最难受的不是「没有数据」，是「一直在转圈」：宿主还活着、请求也真的发过去了，
    /// 只是两段链路叠起来要好几秒。到点先把中转手上那份给手机（标 stale），再取消上游；
    /// 手机下次轮询照常再问一次。
    pub mirror_fallback_ms: u64,

    // ── 加密历史 blob（只存不读）─────────────────────────────────
    /// 历史 blob 仓库开关（`BLOB_STORE`，**默认关**）。
    ///
    /// 关着时中转不落任何 blob，`blobPut` 帧直接忽略、拉取路径也不认领——转发行为
    /// 一个字节都不变。开了之后中转只存密文，不持钥、不解密（见 `blobstore`）。
    pub blob_store: bool,
    /// 单条 blob 上限（字节；默认 5MB，超了拒收并保留旧的）。
    ///
    /// 5MB 是「base64 塞进 JSON 帧后仍落在默认 `MAX_FRAME_BYTES`（8MB）之内」的上界：
    /// 5MB 密文 base64 后约 6.7MB，加帧头与 creds 还有余量。它和 `MAX_FRAME_BYTES`
    /// 是硬耦合的，`MAX_BLOB_BYTES * 4/3 + 余量` 超过帧上限时启动就报错（见
    /// `check_limits`）——**不是静默丢弃**：帧解码层遇到超大帧会断开整条隧道
    /// （`ws.rs` 的 `FrameTooLarge` 分支），一台宿主的 blobPut 配大了会把它的转发一起带走。
    pub max_blob_bytes: usize,
    /// 每个实例的 blob 总量上限（字节；默认 64MB）。
    pub max_blob_per_instance_bytes: usize,
    /// 全局 blob 总量上限（字节；默认 512MB）。超限先淘汰写入实例自己的旧条目。
    pub max_blob_total_bytes: usize,
    /// blob 存活时长（秒；默认 7 天）。读/写时顺手清过期。
    pub blob_ttl_seconds: u64,

    /// 最低可接受的宿主插件版本（`MIN_PLUGIN_VERSION`，**默认空 = 不拦**）。
    ///
    /// 配了值以后，注册帧里报的版本低于它（或者干脆没报——老插件根本没这个字段）的宿主
    /// 会在注册阶段被挡下，手机那侧收到一句带 `plugin_too_old` 的 503，而不是「电脑不在线」。
    /// 门槛只按三段数字比，值形如 `0.4.7`。
    ///
    /// 为什么要有这个：插件升不上去的机器会一直按老协议推东西（每 5 秒整份镜像那一条尤其
    /// 贵）。中转替宿主升不了级，能做的只是在门口把太旧的挡下来，并让手机说清原因。
    pub min_plugin_version: Option<crate::plugin_versions::PluginVersion>,

    /// 隧道注册密钥（`TUNNEL_REGISTER_SECRET`，**默认空 = 不校验**）。
    ///
    /// 配了之后，`register` 帧里自报的 `secret` 必须与它完全相同，否则这条隧道不注册、
    /// 直接断开。不配就维持原样：任何能连上 `/tunnel` 的人都能自报 instanceId——自建中转
    /// 想要这一层就配上，插件侧对应配置项是 `registerSecret`（环境变量 `DSH_RELAY_REGISTER_SECRET`）。
    ///
    /// 只堵「冒名顶替一台正在服务的真宿主」：密钥是部署方的参数，中转不通过任何接口公开它。
    pub tunnel_register_secret: Option<String>,

    // ── 公用中转：按设备限流与连接治理 ────────────────────────────
    /// 公用中转治理开关（`PUBLIC_RELAY_LIMITS`，**默认关**）。
    ///
    /// 打开后才按设备令牌桶限流、限制同设备并发隧道数、按业务帧空闲断链；关着时下面三项
    /// 都是摆设，现网自建中转的转发、心跳、背压口径一个字节都不变。
    pub public_relay_limits: bool,
    /// 每设备速率（字节/秒；`PUBLIC_RELAY_BYTES_PER_SEC`，默认 125000）。
    ///
    /// 1Mbps 按 1,000,000 bit/s 算 = 125000 字节/秒；令牌桶容量取 1 秒量，与插件侧同口径。
    pub public_relay_bytes_per_sec: usize,
    /// 同一设备最多同时占几条隧道（`PUBLIC_RELAY_MAX_TUNNELS_PER_DEVICE`，默认 1）。
    pub public_relay_max_tunnels_per_device: usize,
    /// 业务帧空闲断链（毫秒；`PUBLIC_RELAY_IDLE_TIMEOUT_MS`，默认 300000 = 5 分钟）。
    ///
    /// 只数业务帧：PING/PONG 只证明 socket 活着，不刷新它。到点复用现有心跳任务关链。
    pub public_relay_idle_timeout_ms: u64,

    // ── QUIC 旁挂试点 ──────────────────────────────────────────────
    /// QUIC 试点开关（`QUIC_PILOT`，**默认关**）。
    ///
    /// 打开后在同一 UDP 端口旁挂一条裸 QUIC 监听，只做试点双向流；WSS/TCP 主链路一个
    /// 字节都不改。UDP 绑不上（同端口已被占用等）只打告警，不影响 TCP 服务。
    /// 显式写 `1`/`true`/`yes` 才开。
    pub quic_pilot: bool,
    /// QUIC 证书 PEM 路径（`QUIC_CERT_PATH`，**默认空 = 启动时自签**）。
    ///
    /// 文件里放证书链和 PKCS#8 私钥（两段 PEM 拼在一起）。自签只用于试点，正式测试要让
    /// 客户端信任同一个证书；空值时每次启动都现签一张临时的。
    pub quic_cert_path: Option<String>,

    // ── 自动更新 ─────────────────────────────────────────────────
    /// **默认关**。开了之后这台中转会自己升到更新源上的新版本。
    pub self_update: bool,
    /// 查新版本的间隔（秒）。低于一天或高于一周直接报错，不 clamp。
    pub self_update_interval_seconds: u64,
    /// 更新源基址，按顺序试；每个下面要能取到 `latest.json`。
    ///
    /// 来自 `SELF_UPDATE_SOURCE`（逗号分隔）；没设时用编译期烤进来的那一组
    /// （官方预编译包才有，见 `BUILT_IN_SOURCES`）。
    ///
    /// 多条解决的是一个单点问题：一台机器的更新源写死成一个域名，那个域名倒了（或被墙了）
    /// 这台机器就再也收不到更新，而它自己不会报错——只是日志里每天一条失败。
    pub self_update_sources: Vec<String>,
}

/// 读一个可以为 0 的整数环境变量；越界或非整数直接报错。
///
/// 与 `positive_int` 的区别只有一处：0 是合法值（在这个项目里一律表示「关掉」），
/// 而不是「设错了」。
fn non_negative_int(name: &str, fallback: usize, max: usize) -> Result<usize, String> {
    match env::var(name) {
        Err(_) => Ok(fallback),
        Ok(raw) if raw.is_empty() => Ok(fallback),
        Ok(raw) => {
            let value: i64 = raw
                .trim()
                .parse()
                .map_err(|_| format!("{name} must be an integer between 0 and {max}"))?;
            if value < 0 || (value as u64) > max as u64 {
                return Err(format!("{name} must be an integer between 0 and {max}"));
            }
            Ok(value as usize)
        }
    }
}

/// 读一个正整数环境变量；越界或非整数直接报错。
fn positive_int(name: &str, fallback: usize, max: usize) -> Result<usize, String> {
    match env::var(name) {
        Err(_) => Ok(fallback),
        Ok(raw) if raw.is_empty() => Ok(fallback),
        Ok(raw) => {
            let value: i64 = raw
                .trim()
                .parse()
                .map_err(|_| format!("{name} must be an integer between 1 and {max}"))?;
            if value < 1 || (value as u64) > max as u64 {
                return Err(format!("{name} must be an integer between 1 and {max}"));
            }
            Ok(value as usize)
        }
    }
}

impl Config {
    /// 从环境变量读配置。任何一项越界都返回 Err，由 main 直接退出。
    pub fn from_env() -> Result<Self, String> {
        let config = Config {
            host: env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string()),
            trusted_proxy_cidrs: match env::var("TRUSTED_PROXY_CIDRS") {
                Ok(raw) => crate::headers::parse_trusted_proxies(&raw)?,
                Err(_) => crate::headers::default_trusted_proxies(),
            },
            port: env::var("PORT")
                .ok()
                .and_then(|p| p.trim().parse::<u16>().ok())
                .unwrap_or(8700),

            max_frame_bytes: positive_int("MAX_FRAME_BYTES", 8 * 1024 * 1024, 64 * 1024 * 1024)?,
            // 总闸要比各路由自己的上限宽一截。信封让同样的内容上线时大 4/3，宿主那边
            // 每条路由的上限都跟着放大了；总闸停在 50MB，最大的那条上传会先撞中转，
            // 宿主放大过的上限就白设了。67 ≈ 50 × 4/3。
            max_body_bytes: positive_int("MAX_BODY_BYTES", 67 * 1024 * 1024, 256 * 1024 * 1024)?,
            max_pending: positive_int("MAX_PENDING", 256, 100_000)?,
            // 64：一台手机正常只开两条（会话流 + 设备级流），这个数是给「一台电脑上多台
            // 设备同时在线」和重连抖动留的余量。它按**隧道**（也就是一台宿主电脑）计，不是
            // 全站共享，所以调大不会让一台机器的风暴波及别人；真正的失控闸在宿主那侧。
            max_sse_connections: positive_int("MAX_SSE_CONNECTIONS", 64, 10_000)?,
            // 3：一台手机正常只开两条（会话流 + 设备级流），第三条是切会话时新旧交替的
            // 余量。给到 3 以上只会让陷在重连里的设备多占一会儿名额。
            max_sse_per_device: positive_int("MAX_SSE_PER_DEVICE", 3, 64)?,
            max_ws_connections: positive_int("MAX_WS_CONNECTIONS", 256, 10_000)?,
            max_ws_message_bytes: positive_int("MAX_WS_MESSAGE_BYTES", 8 * 1024 * 1024, 64 * 1024 * 1024)?,
            max_ws_queue_bytes: positive_int("MAX_WS_QUEUE_BYTES", 16 * 1024 * 1024, 128 * 1024 * 1024)?,

            ws_heartbeat_ms: positive_int("WS_HEARTBEAT_MS", 15_000, 600_000)? as u64,
            ws_pong_timeout_ms: positive_int("WS_PONG_TIMEOUT_MS", 60_000, 600_000)? as u64,
            tunnel_heartbeat_ms: positive_int("TUNNEL_HEARTBEAT_MS", 15_000, 600_000)? as u64,
            // 两侧超时刻意不对称（中转 60s > 宿主 45s）：宿主先发现无回应并重连，
            // 中转再回收旧连接，避免宿主仍以为可用时手机先撞上死隧道。
            tunnel_pong_timeout_ms: positive_int("TUNNEL_PONG_TIMEOUT_MS", 60_000, 600_000)? as u64,
            unregistered_timeout_ms: positive_int("UNREGISTERED_TIMEOUT_MS", 5_000, 60_000)? as u64,

            upstream_header_timeout_ms: positive_int("UPSTREAM_HEADER_TIMEOUT_MS", 30_000, 600_000)? as u64,
            debug_sse: matches!(
                env::var("DEBUG_SSE").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            debug_sync_stats: matches!(
                env::var("DEBUG_SYNC_STATS").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            // 缺省开：不设这个变量就是「宿主离线时手机还能看见列表」。显式写 0/false/no
            // 才是纯转发——两种口径都要能被部署方一眼选中，所以不设中间态。
            mirror_cache: !matches!(
                env::var("MIRROR_CACHE").unwrap_or_default().to_ascii_lowercase().as_str(),
                "0" | "false" | "no"
            ),
            // 0 是合法的「关」：谁只想留「隧道不在时兜底」这一半，就把它设成 0。
            mirror_fallback_ms: non_negative_int("MIRROR_FALLBACK_MS", 2_500, 60_000)? as u64,
            // 历史 blob 仓库：默认关，`1`/`true`/`yes` 才开。关时一行行为都不变。
            blob_store: matches!(
                env::var("BLOB_STORE").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            // 四个 blob 限额全按「越界即 Err、不 clamp」解析，与其它可调项同一条规矩。
            max_blob_bytes: positive_int("MAX_BLOB_BYTES", 5 * 1024 * 1024, 64 * 1024 * 1024)?,
            max_blob_per_instance_bytes: positive_int(
                "MAX_BLOB_PER_INSTANCE_BYTES",
                64 * 1024 * 1024,
                1024 * 1024 * 1024,
            )?,
            max_blob_total_bytes: positive_int(
                "MAX_BLOB_TOTAL_BYTES",
                512 * 1024 * 1024,
                8 * 1024 * 1024 * 1024,
            )?,
            // 7 天 = 604800 秒；上限给一年，短于此都按原值生效。
            blob_ttl_seconds: positive_int("BLOB_TTL_SECONDS", 604_800, 365 * 86_400)? as u64,
            self_update: matches!(
                env::var("SELF_UPDATE").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            // 门槛写错就**起不来**：写错一个段位却当成「没配」，看起来生效、实际一个都不拦，
            // 比直接报错难查得多。
            min_plugin_version: match env::var("MIN_PLUGIN_VERSION") {
                Ok(raw) if !raw.trim().is_empty() => Some(
                    crate::plugin_versions::PluginVersion::parse(&raw).ok_or_else(|| {
                        format!("MIN_PLUGIN_VERSION 要形如 0.4.7，收到：{raw}")
                    })?,
                ),
                _ => None,
            },
            // 注册密钥：缺省空串就是「不校验」，与 MIN_PLUGIN_VERSION 同一套「配了才管」的
            // 口径。原样保留，不去空白——它要和插件发来的那串逐字节相同才放行。
            tunnel_register_secret: match env::var("TUNNEL_REGISTER_SECRET") {
                Ok(raw) if !raw.trim().is_empty() => Some(raw),
                _ => None,
            },
            // 公用中转治理：默认关，`1`/`true`/`yes` 才打开；关时下面三项完全不参与判定。
            public_relay_limits: matches!(
                env::var("PUBLIC_RELAY_LIMITS").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            // 1Mbps = 1,000,000 bit/s = 125000 字节/秒。越界报错不 clamp（与其它限额同规矩）。
            public_relay_bytes_per_sec: positive_int("PUBLIC_RELAY_BYTES_PER_SEC", 125_000, 100_000_000)?,
            public_relay_max_tunnels_per_device: positive_int("PUBLIC_RELAY_MAX_TUNNELS_PER_DEVICE", 1, 16)?,
            // 5 分钟；最短 1 秒、最长 1 小时，配置错直接起不来。
            public_relay_idle_timeout_ms: positive_int("PUBLIC_RELAY_IDLE_TIMEOUT_MS", 300_000, 3_600_000)? as u64,
            // QUIC 试点默认关；只有 `QUIC_PILOT=1` 这类显式值才绑 UDP。
            quic_pilot: matches!(
                env::var("QUIC_PILOT").unwrap_or_default().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ),
            // 配了路径就用那份 PEM（证书链 + 私钥）；没配就启动时自签，只用于试点。
            quic_cert_path: match env::var("QUIC_CERT_PATH") {
                Ok(raw) if !raw.trim().is_empty() => Some(raw),
                _ => None,
            },
            // 越界即失败：写 6 小时会被抬成一天的话，配置看着生效、实际不是那个数。
            self_update_interval_seconds: update_interval_seconds()?,
            // 环境变量优先；没设就用编译期烤进来的那组（官方预编译包才有），
            // 源码编出来的这里是空的，维持「必须自己指定」。
            self_update_sources: {
                let from_env = split_sources(&env::var("SELF_UPDATE_SOURCE").unwrap_or_default());
                if from_env.is_empty() {
                    built_in_sources()
                } else {
                    from_env
                }
            },
        };
        config.check_limits()?;
        Ok(config)
    }

    /// 项与项之间的约束：单条 blob 上限必须装得进一帧。
    ///
    /// 只对「这一项真的会被用到」的组合判：`BLOB_STORE` 关着时 `MAX_BLOB_BYTES` 是个
    /// 用不上的数，纯转发部署把它和帧上限配成什么样都不该起不来。
    ///
    /// 判据是 `MAX_BLOB_BYTES * 4/3 + 余量 <= MAX_FRAME_BYTES`：cipher 进帧前先 base64
    /// （膨胀 4/3），再套上帧头与 creds 那份 JSON 要留出余量。越界不 clamp——帧解码层
    /// 遇到超大帧是**断开整条隧道**，配错的表现不是「这条 blobPut 没进去」，而是这台
    /// 宿主经这条中转的转发全断。
    fn check_limits(&self) -> Result<(), String> {
        const FRAME_OVERHEAD: usize = 64 * 1024;
        // 连接治理按契约就是「一台设备一条隧道」：注册表按实例 id 去重，配 2 不会真的
        // 多出一条可服务的隧道，只会让人以为限制了别的东西。直接报错，不静默降级。
        if self.public_relay_limits && self.public_relay_max_tunnels_per_device != 1 {
            return Err(format!(
                "PUBLIC_RELAY_MAX_TUNNELS_PER_DEVICE={} 不受支持：公用中转一台设备只能一条隧道，请配 1",
                self.public_relay_max_tunnels_per_device
            ));
        }
        if !self.blob_store {
            return Ok(());
        }
        let needed = self.max_blob_bytes.saturating_mul(4) / 3 + FRAME_OVERHEAD;
        if needed > self.max_frame_bytes {
            return Err(format!(
                "MAX_BLOB_BYTES={} 放不进 MAX_FRAME_BYTES={}：base64 后加帧头约需 {} 字节，\
                 超帧会断开整条隧道；把 MAX_FRAME_BYTES 抬到 {} 以上，或把 MAX_BLOB_BYTES 调小",
                self.max_blob_bytes, self.max_frame_bytes, needed, needed
            ));
        }
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            trusted_proxy_cidrs: crate::headers::default_trusted_proxies(),
            port: 8700,
            max_frame_bytes: 8 * 1024 * 1024,
            max_body_bytes: 67 * 1024 * 1024,
            max_pending: 256,
            max_sse_connections: 16,
            max_sse_per_device: 3,
            max_ws_connections: 256,
            max_ws_message_bytes: 8 * 1024 * 1024,
            max_ws_queue_bytes: 16 * 1024 * 1024,
            ws_heartbeat_ms: 15_000,
            ws_pong_timeout_ms: 60_000,
            tunnel_heartbeat_ms: 15_000,
            tunnel_pong_timeout_ms: 60_000,
            unregistered_timeout_ms: 5_000,
            upstream_header_timeout_ms: 30_000,
            debug_sse: false,
            debug_sync_stats: false,
            min_plugin_version: None,
            tunnel_register_secret: None,
            public_relay_limits: false,
            public_relay_bytes_per_sec: 125_000,
            public_relay_max_tunnels_per_device: 1,
            public_relay_idle_timeout_ms: 300_000,
            quic_pilot: false,
            quic_cert_path: None,
            mirror_cache: true,
            mirror_fallback_ms: 2_500,
            blob_store: false,
            max_blob_bytes: 5 * 1024 * 1024,
            max_blob_per_instance_bytes: 64 * 1024 * 1024,
            max_blob_total_bytes: 512 * 1024 * 1024,
            blob_ttl_seconds: 604_800,
            self_update: false,
            self_update_interval_seconds: 86_400,
            self_update_sources: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_listener_and_proxy_defaults_are_explicit() {
        let config = Config::default();
        assert_eq!(config.host, "127.0.0.1");
        assert!(crate::headers::trusted_proxy("127.0.0.2".parse().unwrap(), &config.trusted_proxy_cidrs));
        assert!(crate::headers::trusted_proxy("::1".parse().unwrap(), &config.trusted_proxy_cidrs));
        assert!(!crate::headers::trusted_proxy("10.0.0.1".parse().unwrap(), &config.trusted_proxy_cidrs));
    }

    /// 源码编译出来的二进制**不带**默认更新源；官方包带的是流水线烤进去的那组。
    ///
    /// 这条钉住「自己编的那份不会去别人的域名取二进制」——有人 fork 了一份自己编，
    /// 正是这里要拦的场景。所以两种构建都要能过：没烤就空，烤了就按逗号拆开。
    #[test]
    fn built_in_sources_follow_the_build_flag() {
        assert!(
            Config::default().self_update_sources.is_empty(),
            "Config::default 不能指向任何真实域名"
        );
        match option_env!("DSH_RELAY_UPDATE_SOURCE") {
            Some(raw) => {
                assert_eq!(built_in_sources(), split_sources(raw), "烤进去的源要原样拆开");
                assert!(!built_in_sources().is_empty(), "烤了空串等于没烤");
            }
            None => assert!(built_in_sources().is_empty(), "没烤就必须是空"),
        }
    }

    /// 多个更新源：逗号分隔、按顺序、去空白与尾斜杠、丢空项。
    #[test]
    fn parses_multiple_update_sources_in_order() {
        assert_eq!(
            split_sources(" https://cn.example/relay-updates/ , ,https://us.example/relay-updates "),
            vec![
                "https://cn.example/relay-updates".to_string(),
                "https://us.example/relay-updates".to_string()
            ],
            "顺序必须保留：先国内后海外是部署方的决定"
        );
        // 空串与只有逗号都退化成「没有源」，不产生一条空地址去拼 URL。
        assert!(split_sources("").is_empty());
        assert!(split_sources(" , , ").is_empty());
    }

    /// 查新间隔：不设就是一天，写小了报错而不是静默抬上去。
    #[test]
    fn update_interval_is_validated_not_clamped() {
        assert_eq!(parse_update_interval(None).unwrap(), 86_400);
        assert_eq!(parse_update_interval(Some("")).unwrap(), 86_400);
        assert_eq!(parse_update_interval(Some("86400")).unwrap(), 86_400);
        assert_eq!(parse_update_interval(Some("604800")).unwrap(), 604_800);
        for bad in ["21600", "3600", "0", "-1", "604801", "一天"] {
            assert!(
                parse_update_interval(Some(bad)).is_err(),
                "{bad} 必须报错，不能 clamp 成一天"
            );
        }
    }

    #[test]
    fn defaults_match_node_values() {
        let config = Config::from_env().expect("默认配置应该能读出来");
        assert_eq!(config.port, 8700);
        assert_eq!(config.max_frame_bytes, 8 * 1024 * 1024);
        // 按明文上限的 4/3 放大：信封让线上字节变多，总闸不跟着抬，宿主的每路由上限
        // 就会被中转先撞掉。
        assert_eq!(config.max_body_bytes, 67 * 1024 * 1024);
        assert_eq!(config.max_pending, 256);
        // 64 与宿主那条直连闸（`lan-proxy` 的 MAX_UPSTREAM_SSE_CONNECTIONS）同一个数：
        // 两条路通向同一台宿主、同一种资源。16 的时候一台手机的几条被丢弃的连接就能把
        // 走中转的所有设备挡在 429 外面（真机现场见 README 的运维那节）。
        assert_eq!(config.max_sse_connections, 64);
        assert_eq!(config.max_sse_per_device, 3);
        assert_eq!(config.tunnel_heartbeat_ms, 15_000);
        assert_eq!(config.tunnel_pong_timeout_ms, 60_000);
        assert_eq!(config.unregistered_timeout_ms, 5_000, "空连接默认 5 秒收尾");
        assert!(config.mirror_cache, "离线镜像兜底默认开");
        assert_eq!(config.mirror_fallback_ms, 2_500, "弱网兜底默认 2.5 秒");
        assert!(!config.blob_store, "历史 blob 仓库默认关");
        assert_eq!(config.max_blob_bytes, 5 * 1024 * 1024);
        assert_eq!(config.max_blob_per_instance_bytes, 64 * 1024 * 1024);
        assert_eq!(config.max_blob_total_bytes, 512 * 1024 * 1024);
        assert_eq!(config.blob_ttl_seconds, 604_800, "blob 默认 7 天");
        assert!(config.tunnel_register_secret.is_none(), "注册密钥默认不校验");
        assert!(!config.public_relay_limits, "公用中转治理默认关，现网行为不变");
        assert_eq!(config.public_relay_bytes_per_sec, 125_000, "默认 1Mbps = 125000 字节/秒");
        assert_eq!(config.public_relay_max_tunnels_per_device, 1, "默认同设备一条隧道");
        assert_eq!(config.public_relay_idle_timeout_ms, 300_000, "默认业务帧空闲 5 分钟");
    }

    /// 单条 blob 上限必须装得进一帧：装不下是**启动失败**，不是静默丢帧。
    ///
    /// 帧解码层遇到超大帧会断开整条隧道（`ws.rs`），所以配错的表现是这台宿主的转发
    /// 全断，而不是「这条 blobPut 没进去」——必须在加载期挡下来。
    #[test]
    fn blob_limit_must_fit_in_a_frame() {
        let mut config = Config::default();
        config.blob_store = true;
        assert!(config.check_limits().is_ok(), "默认 5MB blob / 8MB 帧要能过");

        // 关着时这一项用不上：纯转发部署怎么配都不该起不来。
        config.blob_store = false;
        config.max_blob_bytes = 64 * 1024 * 1024;
        assert!(config.check_limits().is_ok(), "BLOB_STORE 关着时不判这一对");

        config.blob_store = true;
        assert!(config.check_limits().is_err(), "装不下必须报错，不能 clamp");

        config.max_blob_bytes = 5 * 1024 * 1024;
        config.max_frame_bytes = 4 * 1024 * 1024;
        assert!(config.check_limits().is_err(), "帧上限压小时同样要报错");
    }

    /// 连接上限按契约钉死在 1；开关关时这一项根本用不上，配什么都该照旧启动。
    #[test]
    fn public_relay_tunnel_limit_accepts_only_one_when_enabled() {
        let mut config = Config::default();
        config.public_relay_max_tunnels_per_device = 8;
        assert!(config.check_limits().is_ok(), "开关关时这一项是摆设");

        config.public_relay_limits = true;
        assert!(config.check_limits().is_err(), "配 8 会让人误以为能多开，必须起不来");
        config.public_relay_max_tunnels_per_device = 1;
        assert!(config.check_limits().is_ok(), "契约值 1 必须能启动");
    }

    /// 自动生成的密钥只写一次、权限 0600，重启沿用同一份——宿主不用跟着改。
    #[test]
    fn generated_register_secret_is_written_once_with_owner_only_mode() {
        let dir = std::env::temp_dir().join(format!("dsh-register-secret-{}", uuid::Uuid::new_v4()));
        let path = dir.join(REGISTER_SECRET_FILE);
        let (first, created) = read_or_create_register_secret(&path).unwrap();
        assert!(created);
        assert_eq!(first.len(), 64, "32 字节随机数的十六进制");
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "密钥文件只给属主读");
        }

        let (second, created) = read_or_create_register_secret(&path).unwrap();
        assert!(!created);
        assert_eq!(second, first, "再次启动必须沿用同一份密钥");

        // 配了环境变量就用配置的那份，不碰磁盘。
        let other = dir.join("unused");
        let resolved = resolve_register_secret(Some("configured".into()), &other).unwrap();
        assert_eq!(resolved.0.as_deref(), Some("configured"));
        assert!(resolved.1.is_none());
        assert!(!other.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
