// 2026-12-19：激活码按宿主实例绑定：首次注册自动绑、换实例拒绝、控制台解绑后可重绑；
// 注册帧的准入拒绝先等 wsError 写出去再断链。
// 2026-12-18：重连接管旧隧道改走 kill（打断旧读循环）；心跳判死改用单调钟；
// 手机 WS 的 wsUpgrade 挪到 101 之前，被拒回 503 而不是裸 1006。
// 2026-12-13：公用中转按设备限流（读侧扣桶/拒帧）与业务帧空闲断链，开关默认关。
// 控制帧走独立有界队列并优先投递；帧滞留或长时间无有效投递按 stale 关链。
// 2026-12-08：注册回执加 tunnelAuth（secret / none），把「这次连接校验过没有」告诉宿主。
// 2026-12-08：WS 显式限帧、实例号限长、在线隧道数设上限；握手准入带上设备标识。
// 2026-12-12：QUIC 试点复用上行路径，forward_phone_data 提为 pub(crate)，其余语义不变。
//! 接入宿主隧道，协商有界 blob 上传并桥接保序的手机 WebSocket 流。
//!
//! 两条 WS 路径：
//!   - `/tunnel` —— 宿主的出站隧道。同一时刻只服务一条，新连接取代旧的。
//!   - 其余 —— 手机侧的 WS 桥接，把帧转发进隧道，由宿主连上游。
//!
//! 心跳与半开判定对齐 Node 版：隧道 15s ping、60s 没 pong 就认定死链；手机 WS 同形，
//! 但只 terminate **这一条**，不碰隧道。
//! 上行预排队帧在 wsOpen 后逐帧排空，失败的留在队列里等待再次触发，不会被整批丢掉。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dsh_relay_protocol::{encode_close_payload, t, DecodeOutcome, FrameDecoder, Payload, HEADER_LEN};
use futures_util::{SinkExt, StreamExt};
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::http::RequestHead;
use crate::tunnel::{
    delivery_probe_stalled, frame_is_stale, heartbeat_interval, log, pong_watchdog_should_kill,
    ws_data_bytes, OutFrame, Pending, Tunnel, TunnelSlot, WsPending, CONTROL_QUEUE_CAPACITY,
    TUNNEL_FEED_HIGH_WATER_BYTES, TUNNEL_FEED_LOW_WATER_BYTES, TUNNEL_SOJOURN_MS,
};

type WsReader = BufReader<TcpStream>;

/// 连上之后多久必须自报家门（`UNREGISTERED_TIMEOUT_MS`，见 `Config`）。
///
/// 宿主的注册超时是 8 秒（`relay/tunnel.js` 的 `start()`），正常连接远到不了这一步；
/// 这道闸只收「连上以后再也没说话」的那种，不设的话它们要一直挂到对端 RST 才收尾——
/// 2026-10-27 美国那台实测一天 4,738 条（占全部隧道连接的三分之一），白占槽位与内存。
/// 默认 5 秒：这台 960MB 的机器每连接约占 150KB，空连接多留一秒就是白占一份内存。

/// 累计有多少条隧道「连上但始终没自报家门」。给 `/status` 看趋势。
static UNREGISTERED_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

/// 注册帧实例号的长度上限（字节）。真实实例号是 8 或 32 位十六进制，128 只是防滥用：
/// 实例号会被迁移台账、插件版本台账、镜像账本和日志长期持有，不设上限时一个 8MB 串
/// 会被这几处一起留下。
const MAX_INSTANCE_ID_BYTES: usize = 128;

/// 同时在线的隧道（宿主）数上限。配置里没有同类项，但镜像账本按 `MAX_INSTANCES`
/// （65536）定过一台中转的实例规模，这里对齐同一个量级：公开中转实测 4400 多台在线，
/// 定小了会把真宿主挡在门外，65536 既是保守值又不破坏现网。
const MAX_ONLINE_TUNNELS: usize = 65_536;

pub fn unregistered_timeouts() -> u64 {
    UNREGISTERED_TIMEOUTS.load(Ordering::Relaxed)
}

/// 公用中转业务帧空闲断链的判定（纯函数，守卫可直接喂时钟）。
///
/// 只有开关打开、这条隧道已经自报家门、且距最近一个业务帧超过阈值才成立。
/// PING/PONG 走过时不会推进 `last_business_ms`，所以纯心跳不会把空闲连接救回来。
/// 两个时刻都是**单调经过毫秒**（见 `monotonic_ms`），不是墙钟。
pub(crate) fn business_idle_reached(
    now_ms: i64,
    last_business_ms: i64,
    timeout_ms: i64,
    enabled: bool,
    registered: bool,
) -> bool {
    enabled && registered && now_ms.saturating_sub(last_business_ms) > timeout_ms
}

/// 判死用的单调毫秒：从这条连接自己的零点起算。
///
/// 不能读墙钟：NTP/chrony 校正、虚拟机快照恢复、人工改时间都会让墙钟跳步，向前跳会把
/// 在线隧道一起判死，向后跳让判死窗口整段失灵。宿主侧量同一件事用的是单调时钟
/// （`performance.now()`），同文件另外两个判死探针（帧滞留、有效投递）也吃 `Instant`。
fn monotonic_ms(epoch: Instant) -> i64 {
    epoch.elapsed().as_millis() as i64
}

/// 读侧收下一帧宿主数据前的按设备扣费（帧头 + 载荷）。配置显式传入，给守卫用。
pub(crate) fn read_frame_charges_device(
    tunnel: &Arc<Tunnel>,
    payload_len: usize,
    config: &crate::config::Config,
) -> bool {
    tunnel.take_device_bytes_with(HEADER_LEN + payload_len, config)
}

/// 注册回执的载荷。
///
/// `mirror` 是本节点的镜像口径，宿主据此决定推什么：`MIRROR_CACHE=0` 的纯转发节点收下
/// 整份镜像也只留凭据摘要，正文解析完就丢——那是每台宿主每 5 秒几十 KB 的白推（美国那台
/// 实测入向 1.9MB/s、一天两百多 GB）。说了这一句，宿主就只推摘要帧。
///
/// `tunnelAuth` 说明这次连接是**按密钥校验过**（`"secret"`）还是**没校验**（`"none"`），
/// 宿主据此在面板上提示「这台中转没开注册校验」。老宿主只认帧类型、不读内容，多一个
/// 字段没有任何影响；没有这个字段就按「没校验」处理，所以新宿主 + 老中转也照旧。
///
/// `licenseDevice` / `licenseBoundAt` 只在限制模式且这轮注册把码绑到本实例（或本来
/// 就绑着本实例）时出现，是「绑定生效了」的回执；老宿主不读它，行为不变。
fn registered_ack(
    mirror_cache: bool,
    tunnel_auth: &str,
    license_device: Option<&crate::store::Device>,
) -> String {
    registered_ack_with_blob(
        mirror_cache,
        crate::blob_store().is_some(),
        tunnel_auth,
        license_device,
    )
}

fn registered_ack_with_blob(
    mirror_cache: bool,
    blob: bool,
    tunnel_auth: &str,
    license_device: Option<&crate::store::Device>,
) -> String {
    let mut value = serde_json::json!({"ok":true,"mirror":mirror_cache,"tunnelAuth":tunnel_auth});
    if blob {
        // `ttlSeconds` 是本节点判过期用的空闲时长（`BLOB_TTL_SECONDS`）：宿主按它算续期节拍
        // （TTL/3 再退一段余量），中转把 TTL 调短时宿主的续期跟着走，不会「续期晚于过期」。
        //
        // `credsAck` 说明 creds-only 投放（空 cipher）会回一条带 `credsOnly` 的回执：宿主据此
        // 判断那条 blob 还在不在（TTL 收了 / 中转重启过就回 miss，下一轮重推正文）。
        value["blobUpload"] = serde_json::json!({
            "maxChunkBytes": crate::blobstore::upload::MAX_CHUNK_BYTES,
            "maxBlobBytes": crate::config().max_blob_bytes,
            "ttlSeconds": crate::config().blob_ttl_seconds,
            "credsAck": true,
        });
    }
    if let Some(device) = license_device {
        value["licenseDevice"] = serde_json::json!(device.device_id);
        value["licenseBoundAt"] = serde_json::json!(device.bound_at);
    }
    value.to_string()
}

/// 常量时间比较两个字节串：逐字节异或累加，长度不同也把整轮走完再判。
///
/// 注册密钥是「谁能代表某台宿主」的唯一凭据，用 `==` 会因为提前退出泄露前缀匹配长度。
/// 手写就够，不为这一处引 `subtle`。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

/// 注册密钥判定：返回这次连接采用的校验方式（写进 `registered` 的 `tunnelAuth`），
/// 不匹配返回 None——调用方回 `bad_register_secret` 再断开。
///
/// 没配密钥是 `"none"` 而不是拒绝：默认部署不校验，老宿主照旧能连。
fn registration_auth(expected: Option<&str>, presented: &str) -> Option<&'static str> {
    match expected {
        None => Some("none"),
        Some(expected) => constant_time_eq(presented.as_bytes(), expected.as_bytes()).then_some("secret"),
    }
}

/// 把已经读过请求头的连接接管成 WebSocket。
async fn upgrade(reader: WsReader, head: &RequestHead) -> Option<WebSocketStream<PrefixedStream>> {
    // tokio-tungstenite 的 `from_raw_socket` 需要不含请求头的裸流；已经读掉的头不再参与
    // 握手，所以这里手工构造 101 响应，再把流交给它按服务端角色管理帧。
    let mut reader = reader;
    {
        let stream = reader.get_mut();
        let key = head.header("sec-websocket-key").unwrap_or("");
        let accept = accept_key(key);
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
        );
        if tokio::io::AsyncWriteExt::write_all(stream, response.as_bytes())
            .await
            .is_err()
        {
            return None;
        }
        let _ = tokio::io::AsyncWriteExt::flush(stream).await;
    }
    // 必须把 BufReader 里可能已经缓冲的残留字节一起交给它：客户端收到 101 之后立刻
    // 就会发帧，那些字节可能已经被预读进缓冲里，直接丢进裸流会看不见它们。
    let pending = reader.buffer().to_vec();
    let stream = reader.into_inner();
    let prefixed = PrefixedStream::new(pending, stream);
    // 不显式设上限时 tungstenite 默认单条消息 64MiB：一条恶意/失控的宿主帧就能让中转
    // 在解帧前先吞下 64MiB。这里对齐中转自己的两道上限取较大者——单帧和单条消息都得装得下
    // 最大的合法 blobPut（MAX_BLOB_BYTES 已由 config.check_limits 校验能进一帧）。
    let ws_config = {
        let config = crate::config();
        let limit = config.max_frame_bytes.max(config.max_ws_message_bytes);
        WebSocketConfig {
            max_message_size: Some(limit),
            max_frame_size: Some(limit),
            ..Default::default()
        }
    };
    Some(WebSocketStream::from_raw_socket(prefixed, Role::Server, Some(ws_config)).await)
}

/// RFC 6455 的 `Sec-WebSocket-Accept`：base64(sha1(key + GUID))。
fn accept_key(key: &str) -> String {
    // 不引 sha1/base64 依赖就要自己实现；这里用最小的实现，避免为握手续两个 crate。
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = key.as_bytes().to_vec();
    input.extend_from_slice(GUID.as_bytes());
    base64_encode(&sha1(&input))
}

/// 最小 SHA-1。
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, item) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*item);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// 最小 base64 编码（标准字母表，带 padding）。
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 同一实例重连：新连接已经进表，把旧连接真正收掉。
///
/// **必须走 `kill`，不能只 `mark_closed`**：旧的读循环正阻塞在 `source.next()` 上，标志位
/// 没有任何东西去看它；心跳任务看到 closed 会自己退出，写任务没帧可写也停在 recv 上，于是
/// 那个读循环 future、写任务、开着 blob 仓库时每隧道一个的上传 worker 与 socket 全都留到
/// 进程重启，而且它已不在隧道表里，`/status` 与日志都看不出这一份。kill 的 oneshot 才会
/// 当场把读循环叫醒，由它自己的收尾分支把任务与 fd 还回来。
fn retire_replaced_tunnel(previous: &Arc<Tunnel>) {
    previous.kill("replaced by a newer tunnel of the same instance");
    // 在途请求不必等旧连接的收尾跑起来：这里直接按「上游没了」失败掉。
    crate::proxy::fail_all_pending(previous, "replaced");
}

/// 激活码已经绑在另一台宿主上时的拒绝原文。
///
/// 宿主 `relay/tunnel.js` 按词干 `/bound to another device/i` 把它翻成
/// `license_device_bound`，提示去控制台解绑；改字要两边一起改。
const LICENSE_BOUND_ELSEWHERE: &str =
    "license is bound to another device; unbind it in the relay console first";

/// 限制模式下，把激活码与这台宿主实例对上。
///
/// 控制台的 `/licenses/bind` 是给手机/手工绑定用的，宿主从来没有调用方；这条路径才是
/// 「一个码一台电脑」真正生效的地方：
///   - 码没绑过任何设备：`bind=false` 时只放行不落账（握手先过），`bind=true` 时写入
///     `devices`（device_id = 宿主 instanceId，bound_at = 此刻），也就是**首次注册自动绑定**；
///   - 码已经绑的就是这个实例：刷新 `last_seen_at` 后放行；
///   - 码绑的是别的实例：拒绝，并给出可读原因——宿主把原文翻成「去控制台解绑」；
///   - 控制台解绑会删掉这条设备记录，下一次注册重新走自动绑定，所以解绑后可重绑。
///
/// 开放模式完全不看这一格，也不产生绑定：控制台切到限制模式才启用。
fn license_device_admission(
    console: &crate::console::Console,
    license_code: &str,
    device_id: Option<&str>,
    device_name: &str,
    bind: bool,
) -> Result<Option<crate::store::Device>, String> {
    if console.admission_mode() != "restricted" {
        return Ok(None);
    }
    // 码本身的存在性 / 吊销 / 空码都在这里判，和原来调用 check_admission 的口径一致。
    console.check_admission(license_code, None)?;
    let Some(device_id) = device_id.map(str::trim).filter(|id| !id.is_empty()) else {
        // 没自报设备号（老宿主）：保持原来的行为，不阻断，也不落绑定。
        return Ok(None);
    };
    let code = crate::store::normalize_license_code(license_code);
    let Some(license) = console.store.find_license_by_code(&code) else {
        // check_admission 刚判过；拿到这里只可能是并发删码，按不绑定处理。
        return Ok(None);
    };
    if let Some(device) = console.store.find_device(&license.id, device_id) {
        if device.status == "active" {
            console.store.touch_device(&license.id, device_id);
            return Ok(Some(device));
        }
    }
    if console.store.count_active_devices(&license.id) > 0 {
        return Err(LICENSE_BOUND_ELSEWHERE.to_string());
    }
    if !bind {
        return Ok(None);
    }
    console
        .store
        .bind_device(&license.id, device_id, device_name, "")
        .map(Some)
        // 两个注册同时抢一个没绑过的码时这里会撞 device_limit；对外仍说「绑在别的设备上」，
        // 因为输的那台确实该去控制台看一眼是谁先绑上了。
        .map_err(|_| LICENSE_BOUND_ELSEWHERE.to_string())
}

/// 接管一条宿主隧道。
pub async fn accept_tunnel(
    reader: WsReader,
    head: RequestHead,
    slot: Arc<TunnelSlot>,
    peer: Option<std::net::SocketAddr>,
) -> std::io::Result<()> {
    accept_tunnel_with_console(reader, head, slot, peer, crate::console()).await
}

/// 带控制台接管的入口。生产走上面的 `accept_tunnel`；测试可以塞一份内存库里的控制台，
/// 不必依赖进程级单例（那会串到别的用例）。
pub(crate) async fn accept_tunnel_with_console(
    reader: WsReader,
    head: RequestHead,
    slot: Arc<TunnelSlot>,
    peer: Option<std::net::SocketAddr>,
    console: Option<Arc<crate::console::Console>>,
) -> std::io::Result<()> {
    // 准入：**在握手之前**判，判不过就直接回 401，连 ws 都不建立。
    //
    // 为什么不放在 `register` 帧里：那条路只有真实插件会走。任何人拿一个最简 ws
    // 客户端直接连 `/tunnel`（不注册）就能建起隧道，绕开限制。中转是路径的关口，
    // 判据必须落在门口的协议层，而不是落在某一种客户端的行为里。
    //
    // 激活码从**请求头**带（`x-dsh-license`），不走查询串：查询串会进 nginx 的
    // access log，等于把码写进日志。
    if let Some(console) = console.as_ref() {
        let license = head.header("x-dsh-license").unwrap_or_default();
        let device_id = head
            .header("x-dsh-device")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        if let Err(reason) = license_device_admission(console, license, device_id, "", false) {
            log(format!("tunnel rejected at handshake: {reason}"));
            let mut reader = reader;
            let body = format!(r#"{{"ok":false,"error":"{reason}"}}"#);
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = tokio::io::AsyncWriteExt::write_all(reader.get_mut(), response.as_bytes()).await;
            return Ok(());
        }
    }

    let Some(ws) = upgrade(reader, &head).await else {
        return Ok(());
    };

    let (data_tx, mut data_rx) = mpsc::channel::<OutFrame>(1024);
    let (control_tx, mut control_rx) = mpsc::channel::<OutFrame>(CONTROL_QUEUE_CAPACITY);
    let tunnel = Tunnel::new(data_tx);
    tunnel.install_control_channel(control_tx);
    let blob_tx = crate::blob_store().map(|store| crate::blobstore::upload::spawn(store, Arc::downgrade(&tunnel)));

    // 这里**先不登记**。这台是哪个实例要等 `register` 帧到了才知道，而公用中转上
    // 「谁」决定了后续请求发给谁——先挂上去再改名，中间那段窗口里的请求会发给一台
    // 还没自报家门的机器。
    log(format!(
        "tunnel connected remote={}",
        peer.map(|p| p.to_string()).unwrap_or_default()
    ));

    let (mut sink, mut source) = ws.split();
    // 这条连接自己的单调零点：下面所有判死时刻都是「离它多少毫秒」。
    let clock = Instant::now();
    let last_pong = Arc::new(AtomicI64::new(0));
    // 业务帧最近活跃时刻：ping/pong 不刷新它，只由真正的数据帧推进。
    // 公用中转的空闲断链复用下面这条心跳任务，不另起一套定时器。
    let last_business_ms = Arc::new(AtomicI64::new(0));
    // 关隧道那一刻要能一眼看出「哪台、活了多久、为什么关」。以前只打一句
    // `tunnel closed`，真机上一天断十几次也分不清是中转踢的、被新连接顶掉的，
    // 还是对面悄悄消失——每次都要两边日志对着猜。
    let connected_at = std::time::Instant::now();
    let mut instance_label = "unregistered".to_string();

    // 写任务：控制帧优先取，随后才是数据帧。两条通道都关了才退出。
    // 帧一取出就算离开队列；真正写进 socket 才归还积压并刷新投递探针。
    let backlog = tunnel.backlog_handle();
    let tunnel_for_write = tunnel.clone();
    let business_for_write = last_business_ms.clone();
    let writer = tokio::spawn(async move {
        loop {
            let (frame, control) = tokio::select! {
                biased;
                Some(message) = control_rx.recv() => (message, true),
                Some(message) = data_rx.recv() => (message, false),
                else => break,
            };
            let len = match &frame {
                Message::Binary(bytes) => bytes.len() as i64,
                _ => 0,
            };
            tunnel_for_write.note_dequeued(control);
            tunnel_for_write.set_delivery_busy(true);
            if let Err(error) = sink.send(frame).await {
                log(format!("tunnel write failed: {error}"));
                tunnel_for_write.set_delivery_busy(false);
                break;
            }
            tunnel_for_write.set_delivery_busy(false);
            if !control {
                tunnel_for_write.note_data_delivery();
                business_for_write.store(monotonic_ms(clock), Ordering::SeqCst);
            }
            if len > 0 {
                backlog.fetch_sub(len as i64, Ordering::SeqCst);
            }
            if tunnel_for_write.is_closed() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // 心跳：Delay 拍 + 滞留 / 投递探针。阈值到了真正掐断读循环。
    //
    // 只把 `closed` 置位是不够的——读循环此时阻塞在 `source.next()` 上，标志位没有任何
    // 东西去看它，表现为「日志说终止了，连接还挂着」。所以用一条 oneshot 通知它退出。
    let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<String>();
    tunnel.install_kill_switch(kill_tx);
    let heartbeat = {
        let tunnel = tunnel.clone();
        let last_pong = last_pong.clone();
        let last_business = last_business_ms.clone();
        let config = crate::config();
        tokio::spawn(async move {
            let period = Duration::from_millis(config.tunnel_heartbeat_ms);
            let sojourn = Duration::from_millis(TUNNEL_SOJOURN_MS as u64);
            let mut interval = heartbeat_interval(period);
            let mut was_backpressured = false;
            loop {
                interval.tick().await;
                if tunnel.is_closed() {
                    break;
                }
                let now = Instant::now();
                // 公用中转：只看业务帧的空闲时长。ping/pong 一直有，不算「在用」；
                // 没自报家门的空连接由注册超时先收尾，这里只管已登记的设备。
                if business_idle_reached(
                    monotonic_ms(clock),
                    last_business.load(Ordering::SeqCst),
                    config.public_relay_idle_timeout_ms as i64,
                    config.public_relay_limits,
                    tunnel.instance_id().is_some(),
                ) {
                    tunnel.kill("business frame idle timeout");
                    break;
                }
                let (oldest, data_pending, writing, last_delivery) = tunnel.delivery_snapshot();
                if oldest.map(|at| frame_is_stale(at, now, sojourn)).unwrap_or(false) {
                    tunnel.kill("frame sojourn timeout");
                    break;
                }
                if delivery_probe_stalled(now, last_delivery, data_pending, writing, sojourn) {
                    tunnel.kill("no effective delivery");
                    break;
                }
                // 读端因背压暂停时没轮到读 pong，不能当死链。恢复时重新武装：积压的
                // tick 不补发，否则刚恢复的连接会被连着几拍立刻判死。
                let backpressured = if was_backpressured {
                    tunnel.backlog() > TUNNEL_FEED_LOW_WATER_BYTES
                } else {
                    tunnel.backlog() > TUNNEL_FEED_HIGH_WATER_BYTES
                };
                if backpressured {
                    was_backpressured = true;
                } else {
                    if was_backpressured {
                        was_backpressured = false;
                        interval.reset_at(tokio::time::Instant::now() + period);
                        log("tunnel heartbeat re-armed after backpressure");
                    } else if pong_watchdog_should_kill(
                        monotonic_ms(clock),
                        last_pong.load(Ordering::SeqCst),
                        config.tunnel_pong_timeout_ms as i64,
                        false,
                    ) {
                        tunnel.kill("heartbeat timeout");
                        break;
                    }
                }
                tunnel.send_empty(t::PING, 0);
            }
        })
    };

    // 读循环：解帧 → 代次守卫 → 分发。心跳超时会通过 kill_rx 打断它。
    let mut decoder = FrameDecoder::new(crate::config().max_frame_bytes);
    let mut kill_rx = kill_rx;
    // 注册截止时刻：过了点还挂着 `unregistered` 就直接收尾。守卫让注册成功的连接再也
    // 不走这个分支（`instance_label` 一改，条件就为假）。
    let registration_deadline = tokio::time::sleep(Duration::from_millis(
        crate::config().unregistered_timeout_ms,
    ));
    tokio::pin!(registration_deadline);
    // 带标签是为了两件事能真的「断开」而不是只跳出内层 for：准入被拒要在外层的
    // 读循环上收尾（原来那个裸 break 只跳出 for，隧道其实还连着）。
    let close_reason: Option<String> = 'tunnel: loop {
        let message = tokio::select! {
            next = source.next() => match next {
                Some(Ok(message)) => message,
                Some(Err(error)) => break 'tunnel Some(format!("read error: {error}")),
                None => break 'tunnel Some("stream ended without a close frame (1006)".to_string()),
            },
            reason = &mut kill_rx => {
                let reason = reason.unwrap_or_else(|_| "watchdog closed tunnel".to_string());
                log(format!("tunnel killed by watchdog: {reason}"));
                break 'tunnel Some(reason);
            }
            _ = &mut registration_deadline, if instance_label == "unregistered" => {
                let total = UNREGISTERED_TIMEOUTS.fetch_add(1, Ordering::Relaxed) + 1;
                log(format!("tunnel registration timeout, closing (unregistered so far={total})"));
                break 'tunnel Some("registration timeout".to_string());
            }
        };
        let bytes = match message {
            Message::Binary(bytes) => bytes,
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Text(_text) => continue,
            Message::Close(frame) => {
                break 'tunnel Some(match frame {
                    Some(frame) => format!("peer close code={} reason={}", u16::from(frame.code), frame.reason),
                    None => "peer close without a code".to_string(),
                });
            }
            Message::Frame(_) => continue,
        };
        tunnel.touch();

        // 代次守卫：被取代的旧连接仍可能推帧，不能落进新隧道的 pending。
        if !slot.is_current(&tunnel) {
            break 'tunnel Some("superseded by a newer tunnel".to_string());
        }

        let mut frames: Vec<(u8, u32, Vec<u8>)> = Vec::new();
        let outcome = decoder.push(&bytes, |frame| {
            frames.push((frame.frame_type, frame.id, frame.payload.to_vec()));
        });
        if outcome == DecodeOutcome::FrameTooLarge {
            log("tunnel frame too large, closing");
            break 'tunnel Some("frame too large".to_string());
        }
        for (frame_type, id, payload) in frames {
            tunnel.touch();
            if frame_type == t::PONG {
                last_pong.store(monotonic_ms(clock), Ordering::SeqCst);
                continue;
            }
            if frame_type == t::PING {
                tunnel.send_empty(t::PONG, 0);
                continue;
            }
            // 注册回执：宿主连上后先发 `register`，**等中转回 `registered`** 才算连上，
            // 8 秒收不到就自己断开重连。少了这一步，宿主的隧道一直在「连上→超时→重连」
            // 里打转，而 `/status` 还显示已连接——看着通、实际用不了。
            //
            // 中转按「一条隧道、不解释业务」的边界**不保存也不校验**注册帧里的
            // instanceId / 配对码，只做回执；准入只管激活码（见下面）。
            if frame_type == t::REGISTER {
                let request: serde_json::Value =
                    serde_json::from_slice(&payload).unwrap_or(serde_json::Value::Null);
                let license = request
                    .get("license")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let host_name = request
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                // **实例 id 在注册帧里，这是公用中转分发的唯一依据。**
                // 没带 id 的连接仍然接受（比如老版本宿主），但它收不到任何按实例
                // 分发的请求——宁可让它当哑巴，也不要把别人的请求发给它。
                let instance_id = request
                    .get("instanceId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                // 长度上限：实例号会被多处长期持有（迁移台账、插件版本台账、镜像账本、
                // 日志），不设上限时一条 8MB 的自报串会在登记前就被这几处接住。超了直接
                // 回 wsError 再断——和密钥/版本拒绝同一套收尾，等这一帧真写出去再断。
                if instance_id.len() > MAX_INSTANCE_ID_BYTES {
                    log(format!(
                        "tunnel rejected: instance id too long ({} > {MAX_INSTANCE_ID_BYTES} bytes)",
                        instance_id.len()
                    ));
                    tunnel.send_json(
                        t::WS_ERROR,
                        0,
                        r#"{"code":"instance_id_too_long","message":"instance id too long"}"#,
                    );
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    break 'tunnel Some("instance id too long".to_string());
                }
                // 限制模式准入：握手阶段已经判过一轮（那条对所有客户端生效），这里再判
                // 一次是为了「租期中途被吊销」——连上之后把码吊销掉，宿主的重连会被握手
                // 挡住，而已经在跑的这条也会在下次注册时被踢掉；同时把「码绑在别的实例上」
                // 拦在落账之前。这里只校验不绑定：被密钥/版本/容量挡下的连接不该占走这个码。
                let mut license_device = None;
                if let Some(console) = console.as_ref() {
                    match license_device_admission(
                        console,
                        license,
                        Some(&instance_id),
                        host_name.trim(),
                        false,
                    ) {
                        Ok(device) => license_device = device,
                        Err(reason) => {
                            // 拒绝时**不能回 `registered`**：宿主那半边只看帧类型、不看内容，
                            // 回了它就会当成「连上了」。所以发一条 wsError 说明原因，然后断开。
                            log(format!("tunnel rejected: {reason}"));
                            tunnel.send_json(
                                t::WS_ERROR,
                                0,
                                &serde_json::json!({ "message": reason }).to_string(),
                            );
                            // 帧是经 writer 任务异步写的，立刻 break 会把它一起 abort 掉，
                            // 宿主只看到裸 1006；等它写出去再断，宿主才能把「码绑在别的电脑上」
                            // 和「网络断了」分开（与密钥/版本拒绝同一套收尾）。
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            break 'tunnel Some(format!("admission rejected: {reason}"));
                        }
                    }
                }
                // 注册密钥：配了就必须对上，否则任何人自报一个 instanceId 就能顶掉真宿主、
                // 把那个实例的手机请求（含凭据头）全收走。没配就维持原样放行，自建中转按需开启。
                let expected_secret = crate::config().tunnel_register_secret.clone();
                let presented = request
                    .get("secret")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let Some(tunnel_auth) =
                    registration_auth(expected_secret.as_deref(), presented)
                else {
                    log(format!("tunnel rejected: bad registration secret instance={instance_id}"));
                    // 文案对齐插件 `status.js` 的中转准入识别（`/bad regist\w*\s+secret/i`）。
                    tunnel.send_json(
                        t::WS_ERROR,
                        0,
                        r#"{"code":"bad_register_secret","message":"bad registration secret"}"#,
                    );
                    // 与版本拒绝同一套收尾：等这一帧真的写出去再断，否则宿主只看到一条
                    // 裸 1006，分不出「密钥不对」和「网络断了」。
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    break 'tunnel Some("bad register secret".to_string());
                };
                // 版本门槛：先记账，再看要不要挡。
                //
                // **记账排在拦之前**：挡下来的那台也得留在账上，否则手机来问时中转说不出
                // 「你那台报的是 0.4.6」这句具体的话，`/status` 也永远看不见太旧的有几台。
                let plugin_version = request
                    .get("version")
                    .and_then(|v| v.as_str())
                    .and_then(crate::plugin_versions::PluginVersion::parse);
                if !instance_id.is_empty() {
                    crate::plugin_versions::note(&instance_id, plugin_version);
                }
                if let Some(min) = crate::config().min_plugin_version {
                    // 没报版本 = 未知 = 最旧：老插件根本没这个字段，放它进门等于门槛形同虚设。
                    let too_old = plugin_version.map(|v| v < min).unwrap_or(true);
                    if too_old {
                        if crate::plugin_versions::should_log(&instance_id) {
                            log(format!(
                                "tunnel rejected: plugin too old instance={instance_id} have={} min={min}",
                                plugin_version
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "unknown".to_string())
                            ));
                        }
                        // 与准入拒绝同一套收尾：先说明原因再断。宿主读到 `plugin_too_old`
                        // 就会换三十分钟的节奏，不再按 5 秒撞门（见插件的 OUTDATED_RETRY_MS）。
                        tunnel.send_json(
                            t::WS_ERROR,
                            0,
                            &format!(
                                r#"{{"code":"plugin_too_old","message":"插件版本过旧（当前 {}），请更新后再连：本中转要求 {min} 及以上","min":"{min}","have":"{}","retryAfterMs":1800000}}"#,
                                plugin_version
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "未知".to_string()),
                                plugin_version
                                    .map(|v| v.to_string())
                                    .unwrap_or_default()
                            ),
                        );
                        // **必须等这一帧真的写出去再断**：帧是经 writer 任务异步写的，
                        // 立刻 break 会把还在队列里的 wsError 一起 abort 掉，宿主只看到一条
                        // 光秃秃的 1006，分不出「被版本挡住」和「网络断了」——而那正是这条
                        // 机制存在的意义。200ms 足够 writer 把它塞进内核（对端收到与否不影响
                        // 判定，宿主本来就会重连）。
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        break 'tunnel Some(format!("plugin too old: min={min}"));
                    }
                }
                if instance_id.is_empty() {
                    log("tunnel registered without instanceId; it will receive no requests");
                } else {
                    // 身份也挂到隧道自己身上：按实例记账的地方（迁移台账）只认它，
                    // 免得一条隧道替别家登记。一条连接只认一个身份——同一连接再报一个
                    // 不同的 instanceId 直接拒掉，否则它能自报一批实例、把那些手机请求全揽过来。
                    if !tunnel.bind_instance(&instance_id) {
                        log(format!(
                            "tunnel rejected: instance change on one tunnel bound={} got={instance_id}",
                            tunnel.instance_id().unwrap_or_default()
                        ));
                        tunnel.send_json(
                            t::WS_ERROR,
                            0,
                            r#"{"code":"instance_mismatch","message":"一条隧道只能绑定一个实例"}"#,
                        );
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        break 'tunnel Some("instance change on one tunnel".to_string());
                    }
                    // 诊断（`DEBUG_SYNC_STATS=1`）：这台实例是哪个出口 IP 来的。
                    // 与控制面共用来源规则，异机/容器代理只有显式可信CIDR才可提供来源。
                    if crate::config().debug_sync_stats {
                        let ip = crate::headers::client_ip(peer, &head.headers, &crate::config().trusted_proxy_cidrs);
                        log(format!(
                            "tunnel registered instance={instance_id} ip={} peer={}",
                            ip.map(|ip| ip.to_string()).unwrap_or_else(|| "-".to_string()),
                            peer.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string())
                        ));
                    }
                    // 重报注册（同一个实例、同一条连接）也会走到这里，所以只在第一次
                    // 自报家门时改标签：收尾日志里要的是这条连接的身份，不是最后一次的。
                    if instance_label == "unregistered" {
                        instance_label = instance_id.clone();
                    }
                    // 在线台数上限：只拦「新实例」。已经占槽的实例是它自己重连（替换旧
                    // 连接），不增加台数，必须照旧放行，否则满载时所有宿主都重连不上。
                    if slot.get_for(&instance_id).is_none()
                        && slot.online_count() >= MAX_ONLINE_TUNNELS
                    {
                        log(format!(
                            "tunnel rejected: too many online tunnels ({})",
                            slot.online_count()
                        ));
                        tunnel.send_json(
                            t::WS_ERROR,
                            0,
                            r#"{"code":"too_many_tunnels","message":"relay tunnel limit reached"}"#,
                        );
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        break 'tunnel Some("too many online tunnels".to_string());
                    }
                    // **首次注册把激活码绑到这台宿主实例。** 放在所有拒绝分支之后：
                    // 被密钥/版本/容量挡下的连接不该占走这个码。已经绑着本实例的会走上面的
                    // 快路径；绑着别的实例的（老宿主握手没带 x-dsh-device 的那种）在这里拒绝。
                    if let Some(console) = console.as_ref() {
                        match license_device_admission(
                            console,
                            license,
                            Some(&instance_id),
                            host_name.trim(),
                            true,
                        ) {
                            Ok(device) => license_device = device,
                            Err(reason) => {
                                log(format!("tunnel rejected: {reason}"));
                                tunnel.send_json(
                                    t::WS_ERROR,
                                    0,
                                    &serde_json::json!({ "message": reason }).to_string(),
                                );
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                break 'tunnel Some(format!("admission rejected: {reason}"));
                            }
                        }
                    }
                    if let Some(previous) = slot.register_with_config(&instance_id, tunnel.clone(), &crate::config()) {
                        // 同一台机器的重连：新连接直接赢，把旧的收掉。
                        //
                        // **顺序要紧**：表里已经换成新连接了，这里只处理旧连接自己的收尾
                        // （打断它的读循环 + 让在途请求快速失败），绝不再动表——旧连接那边的
                        // 清理分支晚一步跑起来时会用 `clear_if_current` 自查，指针不是它就不动。
                        log(format!("replacing existing tunnel for instance={instance_id}"));
                        retire_replaced_tunnel(&previous);
                    }
                }
                tunnel.send_json(
                    t::REGISTERED,
                    0,
                    &registered_ack(
                        crate::config().mirror_cache,
                        tunnel_auth,
                        license_device.as_ref(),
                    ),
                );
                continue;
            }
            if matches!(frame_type, t::BLOB_PUT | t::BLOB_DELETE | t::BLOB_OFFSET_QUERY) {
                if tunnel.instance_id().is_none() { continue; }
                if let Some(tx) = blob_tx.as_ref() {
                    // 分片最多约64KiB base64；大整包只允许原有 id0 路径。
                    if id == 0 {
                        // 旧协议没有确认/重发；满队列时只对这条旧连接背压，不能静默丢历史或creds。
                        if tx.send((frame_type, id, payload)).await.is_err() {
                            break 'tunnel Some("blob worker stopped".to_string());
                        }
                    } else if payload.len() > 128 * 1024 || tx.try_send((frame_type, id, payload)).is_err() {
                        tunnel.send_json(t::BLOB_PUT, id as u64, r#"{"ok":false,"nextOffset":0,"done":false,"error":"blob upload queue full or chunk too large"}"#);
                    }
                }
                continue;
            }
            // 公用中转：读侧也按设备扣令牌（帧头 + 载荷），和发往宿主的写侧共用同一个桶。
            // 超额按现有背压口径只拒这一帧：让受影响的请求/WS 就地失败，隧道与别的设备照旧。
            if !read_frame_charges_device(&tunnel, payload.len(), &crate::config()) {
                crate::proxy::reject_rate_limited_frame(&tunnel, frame_type, id as u64);
                continue;
            }
            last_business_ms.store(monotonic_ms(clock), Ordering::SeqCst);
            crate::proxy::handle_tunnel_frame(&tunnel, &instance_label, frame_type, id as u64, &payload);
        }
    };

    drop(blob_tx);
    heartbeat.abort();
    writer.abort();
    tunnel.mark_closed();
    // 把这条从表里摘掉。**只有它还挂在表里时才摘**——被重连顶掉的旧连接晚一步
    // 走到这里，表里已经是新连接了，摘不得。
    let removed = slot.clear_if_current(&tunnel);
    crate::proxy::fail_all_pending(&tunnel, "tunnel closed");
    let close_reason = close_reason
        .unwrap_or_else(|| "stream ended without a close frame (1006)".to_string());
    log(format!(
        "tunnel closed (removed={removed}, online={}, instance={instance_label}, lived={}s, reason={close_reason})",
        slot.online_count(),
        connected_at.elapsed().as_secs()
    ));
    Ok(())
}

/// 接管一条手机 WebSocket 连接。
pub async fn accept_phone_ws(
    reader: WsReader,
    head: RequestHead,
    slot: Arc<TunnelSlot>,
) -> std::io::Result<()> {
    accept_phone_ws_with_config(reader, head, slot, crate::config()).await
}

async fn accept_phone_ws_with_config(
    reader: WsReader, head: RequestHead, slot: Arc<TunnelSlot>, config: Arc<crate::config::Config>,
) -> std::io::Result<()> {
    // 与 HTTP 走同一套分发：手机 WS 也带着 `X-Dsh-Instance`，找不到就不接。
    let instance = head.header("x-dsh-instance").unwrap_or_default();
    let Some(tunnel) = slot.get_for(instance) else {
        let mut reader = reader;
        let stream = reader.get_mut();
        let _ = tokio::io::AsyncWriteExt::write_all(
            stream,
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
        )
        .await;
        return Ok(());
    };

    let id = tunnel.alloc_id();
    let (phone_tx, phone_rx) = mpsc::channel::<Message>(256);
    let phone_bytes = Arc::new(AtomicUsize::new(0));
    let reserved = tunnel.reserve_ws(&config, id, WsPending {
        phone_tx: Some(phone_tx),
        opened: false,
        ready: false,
        queued: VecDeque::new(),
        queued_bytes: 0,
        phone_bytes: phone_bytes.clone(),
        last_active: Instant::now(),
    });
    if !reserved {
        let mut reader = reader;
        crate::http::respond_with(
            &mut reader, 503, "text/plain; charset=utf-8", b"relay resource limit exceeded",
            &[("retry-after".to_string(), "25".to_string())],
        ).await?;
        return Ok(());
    }

    // 告诉宿主：为这个 id 开一条上游 WS。
    //
    // **必须排在 101 之前**：`upgrade()` 一写回 101，这条连接就没有退路了——这一帧被
    // 背压（积压撞上 16MB 硬顶）或按设备限流拒掉时只能 drop socket，手机看到的是裸
    // 1006「刚连上就断网」，分不出是中转拥塞、额度用完还是真的断网。放在升级前，
    // 同样的失败可以是 503 + retry-after（与 HTTP 请求那边可分类的 502/503 对齐）。
    let headers: Vec<(String, String)> = crate::headers::pick_forward_headers(
        head.headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    let payload = serde_json::json!({
        "path": head.routed_path(),
        "headers": headers.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
    })
    .to_string();
    if !tunnel.send_json(t::WS_UPGRADE, id, &payload) {
        let mut reader = reader;
        tunnel.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        crate::http::respond_with(
            &mut reader, 503, "text/plain; charset=utf-8", b"tunnel unavailable",
            &[("retry-after".to_string(), "25".to_string())],
        ).await?;
        return Ok(());
    }

    let Some(ws) = upgrade(reader, &head).await else {
        // 宿主已经在为这个 id 拨上游了：这条手机连接没握上手，得让它把那条上游收掉，
        // 否则它一直挂到隧道下一次整体收尾。
        crate::proxy::close_phone_ws(&tunnel, id, 1011, "phone ws upgrade failed");
        tunnel.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return Ok(());
    };

    bridge_phone_ws(ws, tunnel, id, phone_rx, phone_bytes, config).await;
    Ok(())
}

async fn bridge_phone_ws<S>(
    ws: WebSocketStream<S>, tunnel: Arc<Tunnel>, id: u64, phone_rx: mpsc::Receiver<Message>,
    phone_bytes: Arc<AtomicUsize>, config: Arc<crate::config::Config>,
) where S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {
    bridge_phone_io(ws, tunnel.clone(), id, phone_rx, phone_bytes, config).await;
    tunnel.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

async fn bridge_phone_io<S>(
    ws: WebSocketStream<S>, tunnel: Arc<Tunnel>, id: u64, mut phone_rx: mpsc::Receiver<Message>,
    phone_bytes: Arc<AtomicUsize>, config: Arc<crate::config::Config>,
) where S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {
    let (mut sink, mut source) = ws.split();
    let mut phone_writer = tokio::spawn(async move {
        while let Some(message) = phone_rx.recv().await {
            let bytes = ws_data_bytes(&message);
            let closing = matches!(&message, Message::Close(_));
            let sent = tokio::time::timeout(Duration::from_secs(25), sink.send(message)).await;
            phone_bytes.fetch_sub(bytes, Ordering::SeqCst);
            if !matches!(sent, Ok(Ok(()))) || closing { break; }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), sink.close()).await;
    });

    // 半开判定：15s ping，60s 既没 pong 也没上行帧就 terminate 这一条。
    let heartbeat = {
        let tunnel = tunnel.clone();
        let config = crate::config();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(config.ws_heartbeat_ms));
            loop {
                interval.tick().await;
                let idle = {
                    let pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
                    match pending.get(&id) {
                        Some(Pending::Ws(ws)) if ws.phone_tx.is_some() => ws.last_active.elapsed(),
                        _ => return,
                    }
                };
                if idle > Duration::from_millis(config.ws_pong_timeout_ms) {
                    // 半开：既没 pong 也没上行帧。只关这一条手机 WS，不碰隧道。
                    crate::proxy::close_phone_ws(&tunnel, id, 1001, "ws heartbeat timeout");
                    return;
                }
                // 发 WS 协议层的 ping（客户端栈会自动回 pong），不是隧道的应用层 ping：
                // 应用层 ping 是给宿主的那条连接用的，发错地方手机根本不认识。
                let sender = {
                    let pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
                    match pending.get(&id) {
                        Some(Pending::Ws(entry)) => entry.phone_tx.clone(),
                        _ => None,
                    }
                };
                if let Some(sender) = sender {
                    let _ = sender.try_send(Message::Ping(Vec::new().into()));
                }
            }
        })
    };

    let mut writer_finished = false;
    loop {
        let message = tokio::select! {
            _ = &mut phone_writer => { writer_finished = true; break; }
            message = source.next() => match message {
                Some(Ok(message)) => message,
                _ => break,
            },
        };
        let closing = {
            let mut pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
            match pending.get_mut(&id) {
                Some(Pending::Ws(ws)) => {
                    ws.last_active = Instant::now();
                    ws.phone_tx.is_none()
                }
                _ => break,
            }
        };
        // 宿主终局后仍读手机的在途 pong；不再向宿主送新数据，也不截断下行排空。
        if closing && !matches!(&message, Message::Close(_)) { continue; }
        match message {
            message @ (Message::Text(_) | Message::Binary(_)) => {
                if message.len() > config.max_ws_message_bytes {
                    crate::proxy::close_phone_ws(&tunnel, id, 1009, "ws message too large");
                    continue;
                }
                if !forward_phone_data(&tunnel, id, message, config.max_ws_queue_bytes) {
                    crate::proxy::close_phone_ws(&tunnel, id, 1013, "phone ws backpressure");
                }
            }
            Message::Pong(_) => {
                // pong 也算活着：只认上行帧的话，一个只收不发的连接会被误杀。
                let mut pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(Pending::Ws(entry)) = pending.get_mut(&id) {
                    entry.last_active = Instant::now();
                }
            }
            Message::Ping(payload) => {
                let mut pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(Pending::Ws(entry)) = pending.get_mut(&id) {
                    entry.last_active = Instant::now();
                    if let Some(sender) = entry.phone_tx.as_ref() { let _ = sender.try_send(Message::Pong(payload)); }
                }
            }
            Message::Close(frame) => {
                let code = frame.as_ref().map(|f| u16::from(f.code)).unwrap_or(1000);
                let reason = frame
                    .as_ref()
                    .map(|f| f.reason.to_string())
                    .unwrap_or_default();
                crate::proxy::close_phone_ws(&tunnel, id, code, &reason);
                break;
            }
            Message::Frame(_) => {}
        }
    }

    heartbeat.abort();
    crate::proxy::close_phone_ws(&tunnel, id, 1001, "phone ws disconnected");
    if !writer_finished {
        // 这里只因手机实际断开/报错退出；宿主终局会继续等写端按25s写期限排空。
        phone_writer.abort();
        let _ = phone_writer.await;
    }
    drop(source);
    // 所有队列与socket半边释放后，调用方再统一归还名额。
}

/// wsOpen 后逐帧排空暂存的上行帧：成功的出队，失败的连同后续帧原序留在队列里。
/// 调用者持有 pending 锁，新帧不会插到还没送出的旧帧前面。
pub(crate) fn drain_queued_upstream(tunnel: &Arc<Tunnel>, id: u64, entry: &mut WsPending) -> bool {
    while let Some(message) = entry.queued.pop_front() {
        let bytes = message.len();
        if send_phone_frame(tunnel, id, &message) {
            entry.queued_bytes = entry.queued_bytes.saturating_sub(bytes);
        } else {
            entry.queued.push_front(message);
            break;
        }
    }
    entry.ready = entry.queued.is_empty();
    entry.ready
}

/// pending 锁覆盖判 ready 与发帧，确保 wsOpen 排空队列时新帧不会抢先。
/// QUIC 试点的数据流复用这条上行路径（注册不依赖 WebSocketStream）。
pub(crate) fn forward_phone_data(tunnel: &Arc<Tunnel>, id: u64, message: Message, limit: usize) -> bool {
    let mut pending = tunnel.pending.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Pending::Ws(entry)) = pending.get_mut(&id) else { return false };
    if entry.phone_tx.is_none() { return false; }
    if entry.opened && !entry.ready {
        // 已 wsOpen 但上次排空失败：新上行帧是再次排空的触发点。
        drain_queued_upstream(tunnel, id, entry);
    }
    if !entry.ready {
        return entry.queue_upstream(message, limit);
    }
    send_phone_frame(tunnel, id, &message)
}

pub(crate) fn send_phone_frame(tunnel: &Arc<Tunnel>, id: u64, message: &Message) -> bool {
    match message {
        Message::Text(text) => tunnel.send_frame(t::WS_TEXT, id, Payload::Bytes(text.as_bytes().to_vec())),
        Message::Binary(bytes) => tunnel.send_frame(t::WS_BINARY, id, Payload::Bytes(bytes.to_vec())),
        _ => false,
    }
}

/// 把宿主推回来的 wsClose 载荷变成一个关闭帧。
pub fn close_from_tunnel_payload(payload: &[u8]) -> Message {
    let (code, _raw, _valid, reason) = dsh_relay_protocol::decode_close_payload(payload);
    close_frame(code, &reason)
}

/// 构造一个关闭帧（宿主侧要求关闭时用）。
pub fn close_frame(code: u16, reason: &str) -> Message {
    let payload = encode_close_payload(code, reason);
    let actual_code = u16::from_be_bytes([payload[0], payload[1]]);
    let text = String::from_utf8_lossy(&payload[2..]).into_owned();
    Message::Close(Some(CloseFrame {
        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::from(actual_code),
        reason: text.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone_entry() -> (WsPending, mpsc::Receiver<Message>) {
        let (phone_tx, phone_rx) = mpsc::channel(256);
        (WsPending {
            phone_tx: Some(phone_tx), opened: false, ready: false, queued: VecDeque::new(), queued_bytes: 0,
            phone_bytes: Arc::new(AtomicUsize::new(0)), last_active: Instant::now(),
        }, phone_rx)
    }

    #[test]
    fn phone_frames_wait_for_open_then_reach_host_in_order() {
        let (out, mut frames) = mpsc::channel(8);
        let tunnel = Tunnel::new(out);
        let (entry, mut phone) = phone_entry();
        assert!(tunnel.reserve_ws(&crate::config::Config::default(), 1, entry));
        assert!(forward_phone_data(&tunnel, 1, Message::Text("init".into()), 16));
        assert!(forward_phone_data(&tunnel, 1, Message::Binary(vec![1, 2].into()), 16));
        assert!(frames.try_recv().is_err(), "wsOpen 前不能向宿主送数据");
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_OPEN, 1, &[]);
        assert!(forward_phone_data(&tunnel, 1, Message::Text("next".into()), 16));
        for (kind, payload) in [(t::WS_TEXT, b"init".as_slice()), (t::WS_BINARY, &[1, 2][..]), (t::WS_TEXT, b"next".as_slice())] {
            let Message::Binary(bytes) = frames.try_recv().expect("上行帧") else { panic!("binary frame expected") };
            assert_eq!(bytes.to_vec(), dsh_relay_protocol::encode_frame(kind, 1, &Payload::Bytes(payload.to_vec())).as_slice());
        }
        assert!(phone.try_recv().is_err(), "上行帧不能反送手机");
        let pending = tunnel.pending.lock().unwrap();
        let Some(Pending::Ws(entry)) = pending.get(&1) else { panic!("WS missing") };
        assert!(entry.opened);
        assert!(entry.ready);
        assert!(entry.queued.is_empty());
        assert_eq!(entry.queued_bytes, 0);
    }

    #[test]
    fn ws_open_failed_drain_keeps_queue_and_retries_on_next_frame() {
        let (out, mut frames) = mpsc::channel(16);
        let tunnel = Tunnel::new(out);
        let (entry, _phone) = phone_entry();
        assert!(tunnel.reserve_ws(&crate::config::Config::default(), 1, entry));
        assert!(forward_phone_data(&tunnel, 1, Message::Text("init".into()), 16));
        assert!(forward_phone_data(&tunnel, 1, Message::Text("subscribe".into()), 16));
        // 积压触顶：排空第一帧就失败。
        tunnel.backlog.store(crate::tunnel::MAX_TUNNEL_BUFFERED_BYTES + 1, Ordering::SeqCst);
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_OPEN, 1, &[]);
        {
            let pending = tunnel.pending.lock().unwrap();
            let Some(Pending::Ws(entry)) = pending.get(&1) else { panic!("WS missing") };
            assert!(entry.opened);
            assert!(!entry.ready, "排空失败不能标记就绪");
            assert_eq!(entry.queued.len(), 2, "失败帧与后续帧都要留在队列");
            assert_eq!(entry.queued_bytes, 13);
        }
        assert!(frames.try_recv().is_err(), "失败帧不能悄悄丢掉");
        // 积压回落后，下一个上行帧触发再次排空。
        tunnel.backlog.store(0, Ordering::SeqCst);
        assert!(forward_phone_data(&tunnel, 1, Message::Text("next".into()), 16));
        for payload in ["init", "subscribe", "next"] {
            let Message::Binary(bytes) = frames.try_recv().expect("上行帧") else { panic!("binary frame expected") };
            assert_eq!(bytes.to_vec(), dsh_relay_protocol::encode_frame(t::WS_TEXT, 1, &Payload::Bytes(payload.as_bytes().to_vec())));
        }
        let pending = tunnel.pending.lock().unwrap();
        let Some(Pending::Ws(entry)) = pending.get(&1) else { panic!("WS missing") };
        assert!(entry.ready);
        assert!(entry.queued.is_empty());
        assert_eq!(entry.queued_bytes, 0);
    }

    #[test]
    fn phone_queues_enforce_bytes_and_keep_failed_send_accounting() {
        let (mut entry, mut phone) = phone_entry();
        assert!(entry.queue_upstream(Message::Text("éé".into()), 4));
        assert!(!entry.queue_upstream(Message::Binary(vec![1].into()), 4));
        assert_eq!(entry.queued_bytes, 4, "按UTF-8字节而非字符计量");
        assert!(entry.send_phone(Message::Binary(vec![1, 2, 3, 4].into()), 4));
        assert!(!entry.send_phone(Message::Binary(vec![5].into()), 4));
        assert_eq!(entry.phone_bytes.load(Ordering::SeqCst), 4);
        let message = phone.try_recv().unwrap();
        entry.phone_bytes.fetch_sub(ws_data_bytes(&message), Ordering::SeqCst);
        assert!(entry.send_phone(Message::Binary(vec![5].into()), 4));
        drop(phone);
        let before = entry.phone_bytes.load(Ordering::SeqCst);
        assert!(!entry.send_phone(Message::Text("x".into()), 4));
        assert_eq!(entry.phone_bytes.load(Ordering::SeqCst), before);
    }

    #[test]
    fn ws_downstream_byte_limit_closes_only_the_overloaded_ws() {
        let (out, _frames) = mpsc::channel(8);
        let (control_tx, mut control_rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(out);
        tunnel.install_control_channel(control_tx);
        let (entry, mut phone) = phone_entry();
        entry.phone_bytes.store(crate::config().max_ws_queue_bytes, Ordering::SeqCst);
        assert!(tunnel.reserve_ws(&crate::config(), 1, entry));
        let (other, _other_phone) = phone_entry();
        assert!(tunnel.reserve_ws(&crate::config(), 2, other));
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_BINARY, 1, b"x");
        assert!(matches!(tunnel.pending.lock().unwrap().get(&1), Some(Pending::Ws(entry)) if entry.phone_tx.is_none()), "拥塞流排空前保留占位");
        assert!(tunnel.pending.lock().unwrap().contains_key(&2));
        assert!(matches!(phone.try_recv(), Ok(Message::Close(Some(frame))) if u16::from(frame.code) == 1013));
        let frame = control_rx.try_recv().expect("通知宿主关闭").into_data();
        assert_eq!(frame[0], t::WS_CLOSE);
        assert!(!tunnel.is_closed());
    }

    async fn rejected_phone_request(tunnel: Arc<Tunnel>, config: Arc<crate::config::Config>) -> String {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let slot = Arc::new(TunnelSlot::new());
        slot.register("closing", tunnel);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let head = RequestHead { method: "GET".into(), path: "/api/mobile/v1/ws".into(), query: String::new(), version: "HTTP/1.1".into(), headers: vec![("x-dsh-instance".into(), "closing".into())] };
            accept_phone_ws_with_config(BufReader::new(stream), head, slot, config).await.unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response)).await.unwrap().unwrap();
        server.await.unwrap();
        response
    }

    #[tokio::test]
    async fn host_close_drains_data_despite_inflight_phone_pong_and_holds_capacity() {
        let (host_tx, mut host_frames) = mpsc::channel(16);
        let tunnel = Tunnel::new(host_tx);
        let mut limits = crate::config::Config::default();
        limits.max_pending = 1;
        limits.max_ws_connections = 1;
        let config = Arc::new(limits);
        let (entry, phone_rx) = phone_entry();
        let phone_bytes = entry.phone_bytes.clone();
        assert!(tunnel.reserve_ws(&config, 1, entry));
        let (phone_io, relay_io) = tokio::io::duplex(128);
        let relay = WebSocketStream::from_raw_socket(relay_io, Role::Server, None).await;
        let mut phone = WebSocketStream::from_raw_socket(phone_io, Role::Client, None).await;
        let bridge_tunnel = tunnel.clone();
        let bridge_config = config.clone();
        let bridge = tokio::spawn(async move { bridge_phone_ws(relay, bridge_tunnel, 1, phone_rx, phone_bytes, bridge_config).await; });
        let body = vec![7; 512 * 1024];
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_BINARY, 1, &body);
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_CLOSE, 1, &encode_close_payload(1000, "done"));
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_BINARY, 1, b"late");
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_CLOSE, 1, &encode_close_payload(1000, "duplicate"));
        let before_pong = Instant::now();
        phone.send(Message::Pong(b"inflight".to_vec().into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let seen = matches!(tunnel.pending.lock().unwrap().get(&1), Some(Pending::Ws(entry)) if entry.last_active >= before_pong);
                if seen { break; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!bridge.is_finished(), "宿主终局后的pong不能触发1秒截断");
        assert_eq!(tunnel.ws_count(), 1);
        let response = rejected_phone_request(tunnel.clone(), config.clone()).await;
        assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
        let mut data = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = phone.next().await {
                match message.unwrap() {
                    Message::Binary(bytes) => data.extend_from_slice(&bytes),
                    Message::Close(Some(frame)) => { assert_eq!(frame.reason.to_string(), "done"); break; }
                    Message::Ping(_) | Message::Pong(_) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        }).await.unwrap();
        assert_eq!(data, body, "已接受的数据必须先于Close完整写出");
        tokio::time::timeout(Duration::from_secs(3), bridge).await.unwrap().unwrap();
        assert_eq!(tunnel.ws_count(), 0);
        assert!(host_frames.try_recv().is_err(), "宿主发起Close无需回声，后续pong不能重复通知宿主");
        let (next, _next_rx) = phone_entry();
        assert!(tunnel.reserve_ws(&config, 2, next), "排空后恢复名额");
    }

    #[tokio::test]
    async fn phone_disconnect_releases_blocked_writer_before_capacity() {
        let (out, _frames) = mpsc::channel(16);
        let (control_tx, mut control_rx) = mpsc::channel(16);
        let tunnel = Tunnel::new(out);
        tunnel.install_control_channel(control_tx);
        let (entry, phone_rx) = phone_entry();
        let bytes = entry.phone_bytes.clone();
        assert!(tunnel.reserve_ws(&crate::config(), 1, entry));
        let (phone_io, relay_io) = tokio::io::duplex(128);
        let relay = WebSocketStream::from_raw_socket(relay_io, Role::Server, None).await;
        let bridge_tunnel = tunnel.clone();
        let bridge = tokio::spawn(async move { bridge_phone_ws(relay, bridge_tunnel, 1, phone_rx, bytes, crate::config()).await; });
        crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_BINARY, 1, &vec![8; 512 * 1024]);
        drop(phone_io);
        tokio::time::timeout(Duration::from_secs(3), bridge).await.unwrap().unwrap();
        assert_eq!(tunnel.ws_count(), 0);
        let close = control_rx.try_recv().expect("手机断开通知宿主").into_data();
        assert_eq!(close[0], t::WS_CLOSE);
        assert!(control_rx.try_recv().is_err(), "手机断开只通知宿主一次");
    }

    #[tokio::test]
    async fn full_phone_ws_capacity_returns_503_before_upgrade() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (out, _frames) = mpsc::channel(8);
        let tunnel = Tunnel::new(out);
        for id in 1..=crate::config().max_ws_connections {
            let (entry, _phone) = phone_entry();
            assert!(tunnel.reserve_ws(&crate::config(), id as u64, entry));
        }
        let slot = Arc::new(TunnelSlot::new());
        slot.register("ws-full", tunnel);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            crate::http::serve_connection(stream, slot).await.unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET /api/mobile/v1/ws HTTP/1.1\r\nhost: relay\r\nx-dsh-instance: ws-full\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-key: key\r\n\r\n").await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response)).await.unwrap().unwrap();
        server.await.unwrap();
        assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
        assert!(response.contains("retry-after: 25\r\n"), "{response}");
        assert!(!response.contains("101 Switching"), "不能发残缺升级头");
    }

    /// 重连接管旧隧道：走真实 `/tunnel` 注册路径，kill 要真的叫醒旧连接的读循环，
    /// 并把在途请求按「上游没了」结束。
    ///
    /// 只 `mark_closed` 时这一条必红——读循环还阻塞在 `source.next()` 上，没人看标志位。
    /// 用例刻意不直接调 `retire_replaced_tunnel`：守卫要钉住的是 `accept_tunnel` 注册分支里
    /// 那个接管调用点，有人把那一行改回 `mark_closed` 时必须当场红。
    #[tokio::test]
    async fn replaced_tunnel_is_woken_not_just_marked_closed() {
        use futures_util::{SinkExt as _, StreamExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let slot = Arc::new(TunnelSlot::new());

        // 旧连接：和真隧道一样装好 kill 开关，并在表里占着同一个实例。
        let (out, _frames) = mpsc::channel(8);
        let previous = Tunnel::new(out);
        let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<String>();
        previous.install_kill_switch(kill_tx);
        let (head_tx, head_rx) = tokio::sync::oneshot::channel::<crate::tunnel::HttpHead>();
        let (chunk_tx, mut chunk_rx) = mpsc::channel::<crate::proxy::ResponseChunk>(8);
        previous.pending.lock().unwrap().insert(7, Pending::Http(crate::tunnel::HttpPending {
            sse: false, device: None, head_tx: Some(head_tx), header_deadline: None, idle_deadline: None,
            chunk_tx: Some(chunk_tx), queued_bytes: Arc::new(AtomicUsize::new(0)), paused_at: None,
        }));
        slot.register("same-instance", previous.clone());

        let server = tokio::spawn({
            let slot = slot.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                crate::http::serve_connection(stream, slot).await.unwrap();
            }
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/tunnel"))
            .await
            .expect("握手要过");
        let register = serde_json::json!({"instanceId":"same-instance"}).to_string();
        ws.send(Message::Binary(
            dsh_relay_protocol::encode_frame(t::REGISTER, 0, &Payload::Json(register)).into(),
        ))
        .await
        .unwrap();
        let ack = loop {
            let message = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("等注册回执超时")
                .expect("连接提前断了")
                .unwrap();
            let Message::Binary(bytes) = message else {
                panic!("注册回执应为 binary: {message:?}")
            };
            // 心跳首拍立即发，控制帧优先，可能抢在回执前面到达。
            if bytes[0] == t::PING {
                continue;
            }
            break bytes;
        };
        assert_eq!(ack[0], t::REGISTERED, "新连接要先注册成功");

        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(1), kill_rx).await,
                Ok(Ok(reason)) if reason.contains("replaced")
            ),
            "接管要真的叫醒旧连接；只 mark_closed 时这里收不到 oneshot"
        );
        let head = head_rx.await.expect("等头的请求要收到合成的 502 头");
        assert_eq!(head.status, 502, "隧道没了不是超时，别让上层报 504");
        assert!(matches!(
            chunk_rx.try_recv(),
            Ok(crate::proxy::ResponseChunk::Error(message)) if message.contains("replaced")
        ));
        let current = slot.get_for("same-instance").expect("表里要有新连接");
        assert!(!Arc::ptr_eq(&current, &previous), "表里必须换成新连接");

        drop(ws);
        tokio::time::timeout(Duration::from_secs(3), server).await.expect("连接收尾超时").unwrap();
    }

    /// 测试用控制台：内存库 + 限制模式。不碰进程级单例，免得串到别的用例。
    fn restricted_console() -> Arc<crate::console::Console> {
        let mut config = crate::console::config::ConsoleConfig::from_env();
        config.enabled = true;
        config.db_path = ":memory:".into();
        let console = crate::console::Console::new(config).expect("内存库控制台");
        console
            .store
            .set_setting("admission_mode", "restricted")
            .unwrap();
        console
    }

    /// 一个只跑 `accept_tunnel_with_console` 的循环：每条连接先读请求头，再交给接管函数。
    async fn start_license_relay(
        console: Arc<crate::console::Console>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                let mut reader = tokio::io::BufReader::new(stream);
                let Ok(head) = crate::http::read_request_head(&mut reader).await else {
                    continue;
                };
                let _ = accept_tunnel_with_console(
                    reader,
                    head,
                    Arc::new(TunnelSlot::new()),
                    Some(peer),
                    Some(console.clone()),
                )
                .await;
            }
        });
        (addr, handle)
    }

    async fn dial_tunnel(
        addr: std::net::SocketAddr,
        license: &str,
        device: Option<&str>,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        let mut request = format!("ws://{addr}/tunnel").into_client_request().unwrap();
        if !license.is_empty() {
            request
                .headers_mut()
                .insert("x-dsh-license", HeaderValue::from_str(license).unwrap());
        }
        if let Some(device) = device {
            request
                .headers_mut()
                .insert("x-dsh-device", HeaderValue::from_str(device).unwrap());
        }
        tokio_tungstenite::connect_async(request)
            .await
            .expect("握手应通过")
            .0
    }

    async fn register_host(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
        instance: &str,
        license: &str,
        name: &str,
    ) -> serde_json::Value {
        use futures_util::{SinkExt as _, StreamExt as _};
        let payload = serde_json::json!({"instanceId":instance,"license":license,"name":name});
        ws.send(Message::Binary(
            dsh_relay_protocol::encode_frame(t::REGISTER, 0, &Payload::Json(payload.to_string()))
                .into(),
        ))
        .await
        .unwrap();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("等注册回执超时")
                .expect("连接提前断了")
                .unwrap();
            let Message::Binary(bytes) = message else {
                panic!("注册回执应为 binary: {message:?}")
            };
            // 心跳首拍立即发，控制帧优先，可能抢在回执前面到达。
            if bytes[0] == t::PING {
                continue;
            }
            assert_eq!(bytes[0], t::REGISTERED, "应当注册成功");
            return serde_json::from_slice(&bytes[HEADER_LEN..]).expect("回执是 JSON");
        }
    }

    async fn raw_tunnel_handshake(
        addr: std::net::SocketAddr,
        license: &str,
        device: Option<&str>,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request = format!(
            "GET /tunnel HTTP/1.1\r\nhost: relay\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nx-dsh-license: {license}\r\n"
        );
        if let Some(device) = device {
            request.push_str(&format!("x-dsh-device: {device}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response).await;
        response
    }

    /// 没绑过的码：第一次注册自动绑到宿主实例，回执里带回绑定结果。
    #[tokio::test]
    async fn first_registration_binds_license_to_the_host_instance() {
        let console = restricted_console();
        let license = console.store.create_license(None, "").unwrap();
        let (addr, server) = start_license_relay(console.clone()).await;
        let mut ws = dial_tunnel(addr, &license.code, Some("host-a")).await;
        let ack = register_host(&mut ws, "host-a", &license.code, "Mac A").await;
        assert_eq!(ack["licenseDevice"], "host-a", "回执要说明绑到了哪台宿主");
        assert!(
            ack["licenseBoundAt"].as_str().unwrap_or_default().len() > 10,
            "回执要带绑定时间: {ack}"
        );
        let bound = console
            .store
            .find_device(&license.id, "host-a")
            .expect("首次注册必须落绑定");
        assert_eq!(bound.device_name, "Mac A");
        assert_eq!(bound.status, "active");
        assert_eq!(console.store.count_active_devices(&license.id), 1);
        drop(ws);
        server.abort();
    }

    /// 换了宿主：握手阶段就拒（带可读原因）；老宿主不走握手头时在注册帧拒，
    /// 且 wsError 要先于关闭送达（E4 的守卫）。
    #[tokio::test]
    async fn another_host_is_rejected_and_the_ws_error_is_flushed_before_close() {
        let console = restricted_console();
        let license = console.store.create_license(None, "").unwrap();
        console
            .store
            .bind_device(&license.id, "host-a", "Mac A", "")
            .unwrap();
        let (addr, server) = start_license_relay(console.clone()).await;

        let response = raw_tunnel_handshake(addr, &license.code, Some("host-b")).await;
        assert!(response.starts_with("HTTP/1.1 401 "), "换设备握手必须拒: {response}");
        assert!(
            response.contains("bound to another device"),
            "拒绝要给出可读原因: {response}"
        );

        let mut ws = dial_tunnel(addr, &license.code, None).await;
        use futures_util::{SinkExt as _, StreamExt as _};
        let payload = serde_json::json!({"instanceId":"host-b","license":license.code});
        ws.send(Message::Binary(
            dsh_relay_protocol::encode_frame(t::REGISTER, 0, &Payload::Json(payload.to_string()))
                .into(),
        ))
        .await
        .unwrap();
        let bytes = loop {
            let message = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("等 wsError 超时")
                .expect("连接提前断了")
                .unwrap();
            let Message::Binary(bytes) = message else {
                panic!("注册拒绝应当先收到 binary wsError: {message:?}")
            };
            if bytes[0] == t::PING {
                continue;
            }
            break bytes;
        };
        assert_eq!(bytes[0], t::WS_ERROR, "拒绝帧类型不对");
        let value: serde_json::Value = serde_json::from_slice(&bytes[HEADER_LEN..]).unwrap();
        assert!(
            value["message"]
                .as_str()
                .unwrap_or_default()
                .contains("bound to another device"),
            "wsError 要带上拒绝原因: {value}"
        );
        assert!(
            console.store.find_device(&license.id, "host-b").is_none(),
            "被拒的宿主不能被绑上"
        );
        drop(ws);
        server.abort();
    }

    /// 控制台解绑之后，同一个码可以让下一台宿主绑上。
    #[tokio::test]
    async fn unbinding_lets_the_next_host_bind_the_same_license() {
        let console = restricted_console();
        let license = console.store.create_license(None, "").unwrap();
        console
            .store
            .bind_device(&license.id, "host-a", "Mac A", "")
            .unwrap();
        assert!(console.store.unbind_device(&license.id, "host-a").unwrap());
        let (addr, server) = start_license_relay(console.clone()).await;
        let mut ws = dial_tunnel(addr, &license.code, Some("host-b")).await;
        let ack = register_host(&mut ws, "host-b", &license.code, "Mac B").await;
        assert_eq!(ack["licenseDevice"], "host-b");
        assert!(console.store.find_device(&license.id, "host-a").is_none());
        assert!(console.store.find_device(&license.id, "host-b").is_some());
        drop(ws);
        server.abort();
    }

    /// wsUpgrade 送不出去时要**在升级之前**回 503：101 一旦写出去，这一帧再失败就只能
    /// drop socket，手机拿到裸 1006，分不出是中转拥塞、额度用完还是断网。
    #[tokio::test]
    async fn ws_upgrade_frame_failure_answers_503_before_switching_protocols() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (out, _frames) = mpsc::channel(8);
        let tunnel = Tunnel::new(out);
        // 积压触顶：非控制帧（WS_UPGRADE 正是）一律发不出去。
        tunnel.backlog.store(crate::tunnel::MAX_TUNNEL_BUFFERED_BYTES + 1, Ordering::SeqCst);
        let slot = Arc::new(TunnelSlot::new());
        slot.register("ws-busy", tunnel.clone());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            crate::http::serve_connection(stream, slot).await.unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET /api/mobile/v1/ws HTTP/1.1\r\nhost: relay\r\nx-dsh-instance: ws-busy\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-key: key\r\n\r\n").await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response)).await.unwrap().unwrap();
        server.await.unwrap();
        assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
        assert!(response.contains("retry-after: 25\r\n"), "{response}");
        assert!(!response.contains("101 Switching"), "wsUpgrade 没发出去就不许先升级");
        assert!(tunnel.pending.lock().unwrap().is_empty(), "被拒的这条不能把名额留着");
    }

    #[test]
    fn accept_key_matches_rfc_example() {
        // RFC 6455 §1.3 的示例。
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn sha1_matches_known_digest() {
        // "abc" 的 SHA-1。
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    /// 回执里那个 `mirror` 是宿主唯一的判据，拼错了（少字段、写成字符串）宿主就回落到
    /// 「照推整份」——那是这次要省掉的两百多 GB。两条都钉住。
    #[test]
    fn registered_ack_carries_mirror_flag() {
        assert_eq!(serde_json::from_str::<serde_json::Value>(&registered_ack_with_blob(true, false, "none", None)).unwrap(), serde_json::json!({"ok":true,"mirror":true,"tunnelAuth":"none"}));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&registered_ack_with_blob(false, false, "none", None)).unwrap(), serde_json::json!({"ok":true,"mirror":false,"tunnelAuth":"none"}));
        let capable: serde_json::Value = serde_json::from_str(&registered_ack_with_blob(false, true, "secret", None)).unwrap();
        assert_eq!(capable["blobUpload"]["maxChunkBytes"], 49152);
        assert_eq!(capable["blobUpload"]["maxBlobBytes"], crate::config().max_blob_bytes);
        // 宿主按回执里的 TTL 算续期节拍，不再自己写死 7 天；creds-only 也要回执才认得出 miss。
        assert_eq!(capable["blobUpload"]["ttlSeconds"], crate::config().blob_ttl_seconds);
        assert_eq!(capable["blobUpload"]["credsAck"], true);
        assert_eq!(capable["tunnelAuth"], "secret", "校验过的连接要告诉宿主");
        assert!(capable.get("licenseDevice").is_none(), "没绑定时不许多出这一格");
    }

    /// 注册密钥比较：同值才算过，长度或任一字节不同都必须拒绝。
    #[test]
    fn constant_time_eq_matches_only_identical_secrets() {
        assert!(constant_time_eq(b"s3cret", b"s3cret"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"s3cret", b"s3cres"));
        assert!(!constant_time_eq(b"s3cret", b"s3cret-longer"));
        assert!(!constant_time_eq(b"s3cret", b""));
    }

    /// 没配密钥 → 放行且标明 `none`；配上且对上 → `secret`；配上但对不上 → 拒绝注册。
    #[test]
    fn registration_auth_marks_secret_or_none_and_rejects_mismatch() {
        assert_eq!(registration_auth(None, ""), Some("none"));
        assert_eq!(registration_auth(None, "随便什么"), Some("none"), "没配密钥时不看宿主报什么");
        assert_eq!(registration_auth(Some("s3cret"), "s3cret"), Some("secret"));
        assert_eq!(registration_auth(Some("s3cret"), ""), None);
        assert_eq!(registration_auth(Some("s3cret"), "s3cres"), None, "配了密钥就必须完全一致");
    }

    /// 空闲断链只在开关打开且已登记时生效；纯心跳（pong 一直刷新）不顶用。
    #[test]
    fn business_idle_timeout_is_config_gated_and_ignores_pongs() {
        let now = 300_001i64;
        let last_business = 0i64; // 五分钟没业务帧，pong 再来多少次也不更新它
        assert!(!business_idle_reached(now, last_business, 300_000, false, true), "默认关时绝不因空闲断链");
        assert!(!business_idle_reached(now, last_business, 300_000, true, false), "还没自报家门由注册超时收尾");
        assert!(!business_idle_reached(now, now - 1_000, 300_000, true, true), "有业务帧就还活着");
        assert!(business_idle_reached(now, last_business, 300_000, true, true), "超过阈值必须断开");
    }

    /// 读侧收帧同样扣这台设备的桶；开关关时一分不扣。
    #[test]
    fn read_frames_charge_the_device_bucket_only_when_enabled() {
        let (tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(tx);
        let off = crate::config::Config::default();
        assert!(read_frame_charges_device(&tunnel, 200_000, &off), "默认关时读侧不扣费");

        let mut on = off;
        on.public_relay_limits = true;
        assert!(read_frame_charges_device(&tunnel, 125_000 - HEADER_LEN, &on), "容量就是 1 秒量");
        assert!(!read_frame_charges_device(&tunnel, 100_000, &on), "读侧超额必须拒帧");
    }
}

/// 把一个已经读出来的字节前缀重新接到流前面。
///
/// 存在理由：请求头是用 `BufReader` 读的，它会把后续字节一起预读进缓冲。WebSocket
/// 客户端在收到 101 之后立刻发帧，那些字节就躺在缓冲里——直接 `into_inner()` 会把它们
/// 丢掉，表现为「连上了但一个帧都收不到」。这个包装让读方向先吐前缀，再吐真实流。
pub struct PrefixedStream {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl PrefixedStream {
    pub fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: std::io::Cursor::new(prefix),
            inner,
        }
    }
}

impl tokio::io::AsyncRead for PrefixedStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let remaining = this.prefix.get_ref().len() as u64 - this.prefix.position();
        if remaining > 0 {
            let before = buf.filled().len();
            match std::pin::Pin::new(&mut this.prefix).poll_read(cx, buf) {
                std::task::Poll::Ready(Ok(())) => {
                    // Cursor 读完会返回 Ok 但不填字节；那时继续读真实流。
                    if buf.filled().len() > before {
                        return std::task::Poll::Ready(Ok(()));
                    }
                }
                other => return other,
            }
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PrefixedStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
