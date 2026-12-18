// 2026-12-18：注册帧白名单放行设备凭据头；宿主隧道不在时用试点回退码关链，让客户端回落 WSS。
// 2026-12-12：QUIC 试点服务端切片：旁挂裸 QUIC 双向流，默认关，WSS/TCP 一字不改。
// 2026-12-12：注册时按实例号找宿主隧道并记下 path/最小头部，数据流桥到宿主 WS。
//! QUIC 试点：同一 UDP 端口旁挂的裸 QUIC 双向流。
//!
//! 它不是第二条控制链路：控制、鉴权和按实例分发全部留在 WSS 上。这里只收两类流——
//! 首条流复用 `register` / `registered` 帧做试点握手（实例号 + 现有 `registerSecret`
//! 语义），并从注册帧记下 `path` 与最小头部；之后的流按实例号找到宿主隧道，开一条
//! WS_UPGRADE 把这条双向流桥到宿主：上行 QUIC 字节走 WS_BINARY，宿主下行字节写回 QUIC。
//! 没有新帧类型，帧表三处对齐的事不牵扯到这里。
//!
//! 边界：ALPN 专用值、不开 0-RTT、不做 WebTransport、不做连接迁移。握手 3 秒没完成
//! 就用应用错误码关连接；注册成功之后宿主隧道没了（数据面已无路可走）同样按这个码关链，
//! 两种都让客户端回落 WSS——服务端不改 WSS 行为，回落发生在客户端。不开 `QUIC_PILOT`
//! 时一行 socket 都不绑；绑 UDP 失败只由调用方打告警。
//!
//! 注册帧里可以带一组最小头（白名单见 `FORWARD_HEADER_NAMES`），它们会原样进给宿主的
//! `WS_UPGRADE`。**设备凭据必须由客户端带上这一份**：这条数据流回到宿主自己的预览路由时
//! 还要再判一次鉴权，中转没有、也不该有那枚凭据。

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use dsh_relay_protocol::{encode_frame, t, DecodeOutcome, FrameDecoder, Payload};
use quinn::VarInt;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;
use crate::tunnel::{log, ws_data_bytes, Tunnel, WsPending};

/// 试点专用 ALPN。客户端不报这个值就握手不上，不会误连到别的 QUIC 服务。
pub const ALPN: &[u8] = b"dsh-quic-pilot/1";

/// 首条流完成注册的最后期限。超时关连接，客户端据此回落 WSS。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// 注册帧的最大字节数（含帧头）。
const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
/// 单条 QUIC 流一次读出的字节数。上行逐块转给宿主，不再整条读进内存后回显。
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// 实例号长度上限，与 WSS 注册帧同一道防滥用闸。
const MAX_INSTANCE_ID_BYTES: usize = 128;
/// 注册帧里 `path` 的长度上限；客户端必须带 path，缺省退回根路径。
const MAX_PATH_BYTES: usize = 2048;
/// WS_UPGRADE 只带这几个头：其余名字（含 hop-by-hop 与 host）一概不传给宿主。
///
/// 设备凭据必须在列：这条数据流回到宿主自己的 `/api/mobile/v1/preview` 路由时要再过一遍
/// `authorized()`，缺了 `x-dsh-device-credential` 就是 401，普通预览全部接不通。
const FORWARD_HEADER_NAMES: &[&str] = &[
    "accept",
    "content-type",
    "x-dsh-device",
    "x-dsh-instance",
    "x-dsh-device-credential",
    "authorization",
];
const MAX_FORWARD_HEADERS: usize = 8;
const MAX_HEADER_VALUE_BYTES: usize = 512;
/// 上行半关之后等宿主下行的最长时间；与手机 WS 写端 25s 期限同一量级。
const DOWNLINK_WAIT: Duration = Duration::from_secs(25);
/// 应用层关闭码：客户端看到它就回落到 WSS，不再重试 QUIC。
const FALLBACK_ERROR: u32 = 0x5155_4943;

/// 注册结果：实例号用来按次找隧道，path 与最小头部用来开宿主 WS。
#[derive(Debug)]
struct Registration {
    instance_id: String,
    path: String,
    headers: Vec<(String, String)>,
}

/// 轻量计数器。进程内只有试点这一处写，日志打全四个数，不自建 qlog 解析器。
#[derive(Debug, Default)]
pub struct PilotMetrics {
    /// 握手成功并完成注册的流数。
    pub registrations: AtomicU64,
    /// 注册失败或超时、让客户端回落 WSS 的次数。
    pub fallbacks: AtomicU64,
    /// 注册之后承载试点数据的流数。
    pub streams: AtomicU64,
    /// 收帧、写回、连接建立等出错的次数。
    pub errors: AtomicU64,
}

impl PilotMetrics {
    /// 顺序固定为（注册数、回退数、流数、错误数）。
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.registrations.load(Ordering::Relaxed),
            self.fallbacks.load(Ordering::Relaxed),
            self.streams.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
        )
    }

    fn note(&self, event: &str) {
        let (registrations, fallbacks, streams, errors) = self.snapshot();
        log(format!(
            "quic pilot {event}: registrations={registrations} fallbacks={fallbacks} streams={streams} errors={errors}"
        ));
    }
}

/// 试点监听句柄。调用方拿它记地址与指标；端点本身由 accept 任务持有。
#[derive(Debug, Clone)]
pub struct PilotHandle {
    /// 实际绑上的 UDP 地址（配置端口为 0 时是系统分配的那个）。
    pub addr: SocketAddr,
    pub metrics: Arc<PilotMetrics>,
}

/// 启动旁挂监听。
///
/// `Ok(None)` = 开关关着，一个 socket 都没绑；`Ok(Some(_))` = 已经在监听；
/// `Err(_)` = 显式开了但没起来（地址解析、证书、绑定），调用方只打告警。
/// 必须在 tokio 运行时里调用。
pub fn start(config: Arc<Config>) -> Result<Option<PilotHandle>, String> {
    if !config.quic_pilot {
        return Ok(None);
    }
    if tokio::runtime::Handle::try_current().is_err() {
        return Err("QUIC 试点要在 tokio 运行时里启动".to_string());
    }
    let addr = resolve_bind_addr(&config.host, config.port)?;
    let server_config = build_server_config(&config)?;
    let endpoint = quinn::Endpoint::server(server_config, addr)
        .map_err(|error| format!("绑定 UDP {addr} 失败：{error}"))?;
    let local = endpoint.local_addr().unwrap_or(addr);
    let metrics = Arc::new(PilotMetrics::default());
    let handle = PilotHandle {
        addr: local,
        metrics: metrics.clone(),
    };

    let accept_config = config.clone();
    let accept_metrics = metrics.clone();
    tokio::spawn(async move {
        log(format!("quic pilot 监听 udp={local}"));
        loop {
            let Some(incoming) = endpoint.accept().await else {
                log("quic pilot 监听已停止".to_string());
                break;
            };
            let connection = match incoming.await {
                Ok(connection) => connection,
                Err(_error) => {
                    accept_metrics.errors.fetch_add(1, Ordering::Relaxed);
                    accept_metrics.note("incoming failed");
                    continue;
                }
            };
            let connection_config = accept_config.clone();
            let connection_metrics = accept_metrics.clone();
            tokio::spawn(async move {
                serve_connection(connection, connection_config, connection_metrics).await;
            });
        }
    });
    Ok(Some(handle))
}

/// TCP 侧按主机名绑定，UDP 侧要一个 `SocketAddr`：先按字面量解析，再走系统解析。
fn resolve_bind_addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|error| format!("解析 QUIC 监听地址 {host}:{port} 失败：{error}"))?
        .next()
        .ok_or_else(|| format!("QUIC 监听地址 {host}:{port} 解析不出地址"))
}

fn build_server_config(config: &Config) -> Result<quinn::ServerConfig, String> {
    let (certs, key) = match config.quic_cert_path.as_deref() {
        Some(path) => load_cert_and_key(Path::new(path))?,
        None => self_signed()?,
    };
    let mut rustls_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("QUIC TLS 版本集无效：{error}"))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|error| format!("QUIC 证书不合法：{error}"))?;
    rustls_config.alpn_protocols = vec![ALPN.to_vec()];
    // 0-RTT 关死：试点的首条流一定要走完整注册握手。
    rustls_config.max_early_data_size = 0;
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(rustls_config)
        .map_err(|error| format!("QUIC TLS 初始套件不可用：{error}"))?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(crypto)))
}

/// 自签证书只用于试点：没有固定信任根，每次启动现签一张，重启即换。
fn self_signed() -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .map_err(|error| format!("生成试点自签证书失败：{error}"))?;
    Ok((
        vec![certified.cert.der().clone()],
        PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into()),
    ))
}

/// 配置路径指向一份 PEM：证书链在前，私钥在后。私钥支持 PKCS#8 / PKCS#1 / SEC1。
fn load_cert_and_key(
    path: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读 QUIC 证书 {} 失败：{error}", path.display()))?;
    let mut certs = Vec::new();
    for body in pem_blocks(&text, "CERTIFICATE") {
        let der = STANDARD
            .decode(body)
            .map_err(|error| format!("QUIC 证书 PEM 解码失败：{error}"))?;
        certs.push(CertificateDer::from(der));
    }
    if certs.is_empty() {
        return Err(format!("QUIC 证书 {} 里没有 CERTIFICATE 段", path.display()));
    }
    let key = if let Some(body) = pem_blocks(&text, "PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Pkcs8(
            STANDARD
                .decode(body)
                .map_err(|error| format!("QUIC 私钥 PEM 解码失败：{error}"))?
                .into(),
        )
    } else if let Some(body) = pem_blocks(&text, "RSA PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Pkcs1(
            STANDARD
                .decode(body)
                .map_err(|error| format!("QUIC 私钥 PEM 解码失败：{error}"))?
                .into(),
        )
    } else if let Some(body) = pem_blocks(&text, "EC PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Sec1(
            STANDARD
                .decode(body)
                .map_err(|error| format!("QUIC 私钥 PEM 解码失败：{error}"))?
                .into(),
        )
    } else {
        return Err(format!("QUIC 证书 {} 里没有私钥段", path.display()));
    };
    Ok((certs, key))
}

/// 取出所有 `-----BEGIN <label>----- ... -----END <label>-----` 之间的 base64 文本。
fn pem_blocks(pem: &str, label: &str) -> Vec<String> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(&begin) {
        let after = &rest[start + begin.len()..];
        let Some(stop) = after.find(&end) else {
            break;
        };
        let body: String = after[..stop].chars().filter(|ch| !ch.is_whitespace()).collect();
        if !body.is_empty() {
            out.push(body);
        }
        rest = &after[stop + end.len()..];
    }
    out
}

/// 一条连接：首条流注册握手，后续流各自桥成一条宿主 WS。
async fn serve_connection(
    connection: quinn::Connection,
    config: Arc<Config>,
    metrics: Arc<PilotMetrics>,
) {
    let handshake = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        register_on_first_stream(&connection, &config),
    )
    .await;
    let registration = match handshake {
        Ok(Ok(registration)) => registration,
        Ok(Err(reason)) => {
            metrics.errors.fetch_add(1, Ordering::Relaxed);
            metrics.fallbacks.fetch_add(1, Ordering::Relaxed);
            log(format!("quic pilot 注册失败，回落 WSS：{reason}"));
            metrics.note("fallback");
            connection.close(VarInt::from_u32(FALLBACK_ERROR), b"fallback to wss");
            return;
        }
        Err(_) => {
            metrics.errors.fetch_add(1, Ordering::Relaxed);
            metrics.fallbacks.fetch_add(1, Ordering::Relaxed);
            log("quic pilot 注册超过 3 秒，回落 WSS".to_string());
            metrics.note("fallback");
            connection.close(
                VarInt::from_u32(FALLBACK_ERROR),
                b"handshake timeout, fallback to wss",
            );
            return;
        }
    };

    metrics.registrations.fetch_add(1, Ordering::Relaxed);
    log(format!(
        "quic pilot registered instance={} path={}",
        registration.instance_id, registration.path
    ));
    metrics.note("registered");

    loop {
        let (send, recv) = match connection.accept_bi().await {
            Ok(streams) => streams,
            Err(error) => {
                log(format!("quic pilot 连接结束：{error}"));
                break;
            }
        };
        metrics.streams.fetch_add(1, Ordering::Relaxed);
        // 按实例取当前隧道：宿主中途重连时走新表项，而不是握着注册那一刻的旧连接。
        let Some(tunnel) = crate::slot().get_for(&registration.instance_id) else {
            metrics.errors.fetch_add(1, Ordering::Relaxed);
            log(format!(
                "quic pilot 数据流找不到实例 {} 的宿主隧道",
                registration.instance_id
            ));
            metrics.note("stream error");
            // 宿主隧道没了，这条试点连接上再开多少条流都一样：用回退码明确关掉，
            // 客户端据此走 WSS/TCP，而不是挂在一条已经无路可走的 QUIC 上等空闲超时。
            connection.close(
                VarInt::from_u32(FALLBACK_ERROR),
                b"host tunnel gone, fallback to wss",
            );
            break;
        };
        let id = tunnel.alloc_id();
        let stream_metrics = metrics.clone();
        let stream_config = config.clone();
        let stream_path = registration.path.clone();
        let stream_headers = registration.headers.clone();
        tokio::spawn(async move {
            bridge_data_stream(
                tunnel, id, stream_config, stream_path, stream_headers, send, recv,
                stream_metrics,
            )
            .await;
        });
    }
}

/// 把一条 QUIC 双向流接到宿主 WS：上行 Message::Binary，下行写回 QUIC。
async fn bridge_data_stream(
    tunnel: Arc<Tunnel>,
    id: u64,
    config: Arc<Config>,
    path: String,
    headers: Vec<(String, String)>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    metrics: Arc<PilotMetrics>,
) {
    let (phone_tx, mut phone_rx) = mpsc::channel::<Message>(256);
    let phone_bytes = Arc::new(AtomicUsize::new(0));
    let entry = WsPending {
        phone_tx: Some(phone_tx),
        opened: false,
        ready: false,
        queued: VecDeque::new(),
        queued_bytes: 0,
        phone_bytes: phone_bytes.clone(),
        last_active: Instant::now(),
    };
    if !tunnel.reserve_ws(&config, id, entry) {
        metrics.errors.fetch_add(1, Ordering::Relaxed);
        log(format!("quic pilot 数据流 id={id} 占位失败"));
        metrics.note("stream error");
        let _ = send.finish();
        return;
    }

    let payload = serde_json::json!({
        "path": path,
        "headers": headers.into_iter().collect::<BTreeMap<_, _>>(),
    })
    .to_string();
    if !tunnel.send_json(t::WS_UPGRADE, id, &payload) {
        metrics.errors.fetch_add(1, Ordering::Relaxed);
        log(format!("quic pilot 数据流 id={id} 发 WS_UPGRADE 失败"));
        metrics.note("stream error");
        tunnel.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let _ = send.finish();
        return;
    }

    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut half_closed = false;
    let mut failure: Option<String> = None;
    loop {
        // 客户端 finish 了发送半边：不再读上行，但等宿主把下行写完。
        if half_closed {
            let message = match tokio::time::timeout(DOWNLINK_WAIT, phone_rx.recv()).await {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(_) => {
                    failure = Some("下行等待超时".to_string());
                    break;
                }
            };
            if matches!(message, Message::Close(_)) {
                break;
            }
            if let Err(error) = write_downlink(&mut send, message, &phone_bytes).await {
                failure = Some(error);
                break;
            }
            continue;
        }

        tokio::select! {
            read = recv.read(&mut buf) => match read {
                Ok(Some(n)) => {
                    // 与手机 WS 同一条上行路径：未 wsOpen 前由 forward_phone_data 暂存，
                    // 队列/字节超限时只关这一条，不碰宿主隧道。
                    let message = Message::Binary(buf[..n].to_vec().into());
                    if !crate::ws::forward_phone_data(&tunnel, id, message, config.max_ws_queue_bytes) {
                        failure = Some("上行背压或宿主已关闭".to_string());
                        break;
                    }
                }
                Ok(None) => half_closed = true,
                Err(error) => {
                    failure = Some(format!("上行读失败：{error}"));
                    break;
                }
            },
            message = phone_rx.recv() => match message {
                Some(message) if matches!(message, Message::Close(_)) => break,
                Some(message) => {
                    if let Err(error) = write_downlink(&mut send, message, &phone_bytes).await {
                        failure = Some(error);
                        break;
                    }
                }
                None => break,
            },
        }
    }

    let failed = failure.is_some();
    let (code, reason) = match failure {
        Some(reason) => (1011u16, reason),
        None => (1000u16, "quic stream done".to_string()),
    };
    // 宿主已发 WS_CLOSE 时 phone_tx 已被取走，这里变成空操作；其它收尾都补一条关闭帧。
    crate::proxy::close_phone_ws(&tunnel, id, code, &reason);
    tunnel.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    if failed {
        metrics.errors.fetch_add(1, Ordering::Relaxed);
        metrics.note("stream error");
    } else {
        metrics.note("stream end");
    }
    let _ = send.finish();
}

/// 宿主下行写回 QUIC：写完才归还 WsPending 的字节预算，和手机 WS 写端同一套记账。
async fn write_downlink(
    send: &mut quinn::SendStream,
    message: Message,
    phone_bytes: &Arc<AtomicUsize>,
) -> Result<(), String> {
    let bytes = ws_data_bytes(&message);
    let written = match message {
        Message::Binary(bytes) => send.write_all(&bytes).await.map_err(|e| format!("{e}")),
        Message::Text(text) => send.write_all(text.as_bytes()).await.map_err(|e| format!("{e}")),
        _ => Ok(()),
    };
    phone_bytes.fetch_sub(bytes, Ordering::SeqCst);
    written
}

/// 首条流必须是 id=0 的 `register` 帧，回一条 id=0 的 `registered` 帧。
/// 帧类型与注册密钥语义照搬 WSS，不新增帧类型，也不往 WSS 的隧道表登记——
/// 这里只**查**一次表确认宿主在线，登记与分发仍由 WSS 的 register 帧负责。
async fn register_on_first_stream(
    connection: &quinn::Connection,
    config: &Config,
) -> Result<Registration, String> {
    let (mut send, mut recv) = connection
        .accept_bi()
        .await
        .map_err(|error| format!("首条流没到：{error}"))?;
    let bytes = recv
        .read_to_end(MAX_HANDSHAKE_BYTES)
        .await
        .map_err(|error| format!("读注册帧失败：{error}"))?;
    let mut decoder = FrameDecoder::new(MAX_HANDSHAKE_BYTES);
    let mut register = None;
    if decoder.push(&bytes, |frame| {
        if frame.frame_type == t::REGISTER {
            register = Some((frame.id, frame.payload.to_vec()));
        }
    }) == DecodeOutcome::FrameTooLarge
    {
        return Err("注册帧过大".to_string());
    }
    let (id, payload) = register.ok_or_else(|| "首条流不是 register 帧".to_string())?;
    if id != 0 {
        return Err("register 帧 id 必须是 0".to_string());
    }
    let request: serde_json::Value =
        serde_json::from_slice(&payload).unwrap_or(serde_json::Value::Null);
    let instance_id = request
        .get("instanceId")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if instance_id.is_empty() || instance_id.len() > MAX_INSTANCE_ID_BYTES {
        return Err(format!(
            "注册帧实例号非法（{} 字节）",
            instance_id.len()
        ));
    }
    // 注册密钥判定必须留在回执之前：没配放行并标 none，配了必须逐字节相同。
    let presented = request
        .get("secret")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let tunnel_auth = match config.tunnel_register_secret.as_deref() {
        None => "none",
        Some(expected) if constant_time_eq(presented.as_bytes(), expected.as_bytes()) => "secret",
        Some(_) => return Err("注册密钥不匹配".to_string()),
    };

    // 试点数据面的宿主必须已经通过 WSS 注册在表里；查不到就回失败并计一次回退。
    // 只查不写：QUIC 握手不改变 WSS 控制链路，也不顶掉任何人的隧道。
    if crate::slot().get_for(&instance_id).is_none() {
        return Err(format!("实例 {instance_id} 没有在线宿主隧道"));
    }

    // 客户端用 --path 把目标路径写进注册帧。缺省给根路径，非法值不当放行。
    let path = request
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or("/")
        .trim()
        .to_string();
    if path.is_empty()
        || !path.starts_with('/')
        || path.len() > MAX_PATH_BYTES
        || path.chars().any(|ch| ch.is_control())
    {
        return Err(format!("注册帧 path 非法（{} 字节）", path.len()));
    }

    // 只挑一份最小安全集合给宿主：白名单之外（含 hop-by-hop / host）一概不带。
    let mut headers = Vec::new();
    if let Some(map) = request.get("headers").and_then(|value| value.as_object()) {
        for (name, value) in map {
            let Some(value) = value.as_str() else { continue };
            let lower = name.to_ascii_lowercase();
            if !FORWARD_HEADER_NAMES.contains(&lower.as_str())
                || value.len() > MAX_HEADER_VALUE_BYTES
                || headers.len() >= MAX_FORWARD_HEADERS
            {
                continue;
            }
            headers.push((lower, value.to_string()));
        }
    }

    let ack = serde_json::json!({
        "ok": true,
        "mirror": config.mirror_cache,
        "tunnelAuth": tunnel_auth,
    })
    .to_string();
    send.write_all(&encode_frame(t::REGISTERED, 0, &Payload::Json(ack)))
        .await
        .map_err(|error| format!("回 registered 失败：{error}"))?;
    send.finish()
        .map_err(|error| format!("registered 收尾失败：{error}"))?;
    Ok(Registration {
        instance_id,
        path,
        headers,
    })
}

/// 同 `ws.rs`：注册密钥逐字节异或累加，长度不同也把整轮走完，提前退出会泄露前缀长度。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成一份证书 PEM 并写盘，让服务端走「配置路径」那条分支，客户端把它当信任根。
    fn cert_pem_in(dir: &std::path::Path) -> (std::path::PathBuf, CertificateDer<'static>) {
        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        let der = certified.cert.der().clone();
        let path = dir.join("cert.pem");
        std::fs::write(
            &path,
            format!("{}{}", certified.cert.pem(), certified.key_pair.serialize_pem()),
        )
        .unwrap();
        (path, der)
    }

    fn client_endpoint(cert: CertificateDer<'static>) -> quinn::Endpoint {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut rustls_client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        rustls_client.alpn_protocols = vec![ALPN.to_vec()];
        let client_config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(rustls_client).unwrap(),
        ));
        let mut endpoint =
            quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        endpoint.set_default_client_config(client_config);
        endpoint
    }

    /// 起一份显式打开的试点，返回临时目录（调用方负责删）、客户端信任的证书与句柄。
    fn start_pilot_with_cert() -> (std::path::PathBuf, CertificateDer<'static>, PilotHandle) {
        let dir = std::env::temp_dir().join(format!("dsh-quic-pilot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pem, cert) = cert_pem_in(&dir);
        let mut config = Config::default();
        config.quic_pilot = true;
        config.quic_cert_path = Some(pem.to_string_lossy().into_owned());
        config.port = 0;
        let handle = start(Arc::new(config)).unwrap().expect("显式开试点就该监听");
        (dir, cert, handle)
    }

    fn register_frame(payload: &str) -> Vec<u8> {
        encode_frame(t::REGISTER, 0, &Payload::Json(payload.to_string()))
    }

    fn registered_payload(bytes: &[u8]) -> serde_json::Value {
        let mut decoder = FrameDecoder::new(MAX_HANDSHAKE_BYTES);
        let mut registered = None;
        decoder.push(bytes, |frame| {
            if frame.frame_type == t::REGISTERED {
                registered = Some(frame.payload.to_vec());
            }
        });
        serde_json::from_slice(&registered.expect("必须回 registered 帧")).unwrap()
    }

    /// 一条 QUIC 数据流：宿主收到 WS_UPGRADE / WS_BINARY，并把数据写回 QUIC 流。
    #[tokio::test]
    async fn data_stream_reaches_host_tunnel_and_downlink_returns() {
        let (dir, cert, handle) = start_pilot_with_cert();
        const INSTANCE: &str = "quic-pilot-bridge-test";

        let (host_tx, mut host_rx) = mpsc::channel::<Message>(64);
        let tunnel = Tunnel::new(host_tx);
        crate::slot().register(INSTANCE, tunnel.clone());
        let host = {
            let tunnel = tunnel.clone();
            tokio::spawn(async move {
                let mut decoder = FrameDecoder::new(MAX_HANDSHAKE_BYTES);
                let mut upgrade: Option<(u32, serde_json::Value)> = None;
                let mut binary = None;
                while let Some(Message::Binary(bytes)) = host_rx.recv().await {
                    let mut frames = Vec::new();
                    decoder.push(&bytes, |frame| {
                        frames.push((frame.frame_type, frame.id, frame.payload.to_vec()));
                    });
                    for (kind, id, payload) in frames {
                        if kind == t::WS_UPGRADE {
                            upgrade = Some((id, serde_json::from_slice(&payload).unwrap()));
                            crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_OPEN, id as u64, &[]);
                        } else if kind == t::WS_BINARY {
                            crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_BINARY, id as u64, &payload);
                            let close = dsh_relay_protocol::encode_close_payload(1000, "done");
                            crate::proxy::handle_tunnel_frame(&tunnel, "", t::WS_CLOSE, id as u64, &close);
                            binary = Some(payload);
                        }
                    }
                    if binary.is_some() {
                        break;
                    }
                }
                (upgrade, binary)
            })
        };

        let client = client_endpoint(cert);
        let connection = client
            .connect(handle.addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let register = register_frame(
            r#"{"instanceId":"quic-pilot-bridge-test","secret":"","path":"/api/preview","headers":{"X-Dsh-Device":"unit","X-Dsh-Device-Credential":"cred-1","Connection":"drop","Host":"drop"}}"#,
        );
        send.write_all(&register).await.unwrap();
        send.finish().unwrap();
        let ack = registered_payload(&recv.read_to_end(MAX_HANDSHAKE_BYTES).await.unwrap());
        assert_eq!(ack["ok"], true);
        assert_eq!(ack["tunnelAuth"], "none");

        let payload = b"quic pilot preview payload";
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(payload).await.unwrap();
        send.finish().unwrap();
        let downlink = recv.read_to_end(MAX_HANDSHAKE_BYTES).await.unwrap();
        assert_eq!(downlink, payload);

        let (upgrade, binary) = tokio::time::timeout(Duration::from_secs(5), host)
            .await
            .expect("宿主应在 5 秒内收到转发帧")
            .unwrap();
        let (id, upgrade) = upgrade.expect("宿主应收到 WS_UPGRADE");
        assert!(id > 0, "WS id 从 1 开始分配");
        assert_eq!(upgrade["path"], "/api/preview");
        assert_eq!(upgrade["headers"]["x-dsh-device"], "unit");
        assert_eq!(
            upgrade["headers"]["x-dsh-device-credential"], "cred-1",
            "宿主自己的预览路由还要再判一次鉴权，凭据必须跟着注册帧过去"
        );
        assert!(upgrade["headers"].get("connection").is_none(), "hop-by-hop 头不能带给宿主");
        assert!(upgrade["headers"].get("host").is_none(), "host 头不能带给宿主");
        assert_eq!(binary.expect("宿主应收到 WS_BINARY"), payload.to_vec());

        let (registrations, fallbacks, streams, errors) = handle.metrics.snapshot();
        assert_eq!(registrations, 1);
        assert_eq!(fallbacks, 0);
        assert_eq!(streams, 1);
        assert_eq!(errors, 0);

        connection.close(VarInt::from_u32(0), b"test done");
        crate::slot().clear_if_current(&tunnel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 没有在线宿主隧道时注册失败，回落 WSS 并计一次回退。
    #[tokio::test]
    async fn registration_without_host_tunnel_falls_back() {
        let (dir, cert, handle) = start_pilot_with_cert();
        let client = client_endpoint(cert);
        let connection = client
            .connect(handle.addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _recv) = connection.open_bi().await.unwrap();
        send.write_all(&register_frame(
            r#"{"instanceId":"quic-pilot-no-host","secret":"","path":"/api/preview"}"#,
        ))
        .await
        .unwrap();
        send.finish().unwrap();

        let closed = tokio::time::timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("连接应被服务端主动关掉");
        let quinn::ConnectionError::ApplicationClosed(close) = closed else {
            panic!("应带应用错误码回落，实际是 {closed}");
        };
        assert_eq!(close.error_code, VarInt::from_u32(FALLBACK_ERROR));

        let (registrations, fallbacks, streams, errors) = handle.metrics.snapshot();
        assert_eq!(registrations, 0);
        assert_eq!(fallbacks, 1);
        assert_eq!(streams, 0);
        assert_eq!(errors, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 注册之后宿主隧道没了：数据面已无路可走，用同一个回退码关链，
    /// 客户端据此走 WSS，而不是挂在一条 QUIC 上等空闲超时。
    #[tokio::test]
    async fn data_stream_without_host_tunnel_closes_with_fallback_code() {
        let (dir, cert, handle) = start_pilot_with_cert();
        const INSTANCE: &str = "quic-pilot-host-gone";
        let (host_tx, _host_rx) = mpsc::channel::<Message>(8);
        let tunnel = Tunnel::new(host_tx);
        crate::slot().register(INSTANCE, tunnel.clone());

        let client = client_endpoint(cert);
        let connection = client
            .connect(handle.addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&register_frame(&format!(
            r#"{{"instanceId":"{INSTANCE}","secret":"","path":"/api/preview"}}"#
        )))
        .await
        .unwrap();
        send.finish().unwrap();
        let ack = registered_payload(&recv.read_to_end(MAX_HANDSHAKE_BYTES).await.unwrap());
        assert_eq!(ack["ok"], true);

        // 宿主走掉：表里那条被摘掉，数据面已经没有可去的隧道。
        crate::slot().clear_if_current(&tunnel);
        let (mut data_send, _data_recv) = connection.open_bi().await.unwrap();
        // 对端要收到字节才会把这条流交给 accept loop（QUIC 流是随第一个数据帧出现的）。
        data_send.write_all(b"preview bytes").await.unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("宿主隧道没了要主动关链，别让客户端自己等超时");
        let quinn::ConnectionError::ApplicationClosed(close) = closed else {
            panic!("应带应用回退码，实际是 {closed}");
        };
        assert_eq!(close.error_code, VarInt::from_u32(FALLBACK_ERROR));
        assert!(handle.metrics.snapshot().3 >= 1, "要记一次数据面错误");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 首条流 3 秒没完成注册就回落，计数与错误码都不变。
    #[tokio::test]
    async fn handshake_timeout_falls_back() {
        let (dir, cert, handle) = start_pilot_with_cert();
        let client = client_endpoint(cert);
        let connection = client
            .connect(handle.addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        // 开流但一个字节都不发：服务端卡在读注册帧，直到 3 秒超时。
        let _stream = connection.open_bi().await.unwrap();

        let closed = tokio::time::timeout(Duration::from_secs(8), connection.closed())
            .await
            .expect("3 秒后应主动关连接");
        let quinn::ConnectionError::ApplicationClosed(close) = closed else {
            panic!("超时也应带回落错误码，实际是 {closed}");
        };
        assert_eq!(close.error_code, VarInt::from_u32(FALLBACK_ERROR));

        let (registrations, fallbacks, streams, errors) = handle.metrics.snapshot();
        assert_eq!(registrations, 0);
        assert_eq!(fallbacks, 1);
        assert_eq!(streams, 0);
        assert_eq!(errors, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 默认关闭时连 socket 都不绑，更不会有监听任务。
    #[tokio::test]
    async fn default_off_does_not_bind_a_listener() {
        let config = Arc::new(Config::default());
        assert!(!config.quic_pilot, "试点默认必须关");
        match start(config) {
            Ok(None) => {}
            Ok(Some(handle)) => panic!("默认关时不能监听，实际绑在 {}", handle.addr),
            Err(message) => panic!("默认关时不该碰证书或地址解析：{message}"),
        }
    }
}
