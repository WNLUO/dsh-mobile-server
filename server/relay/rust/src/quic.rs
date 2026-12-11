// 2026-12-12：QUIC 试点服务端切片：旁挂裸 QUIC 双向流，默认关，WSS/TCP 一字不改。
//! QUIC 试点：同一 UDP 端口旁挂的裸 QUIC 双向流。
//!
//! 它不是第二条转发链路：控制、鉴权和按实例分发全部留在 WSS 上。这里只收两类流——
//! 首条流复用 `register` / `registered` 帧做试点握手（实例号 + 现有 `registerSecret`
//! 语义），之后的流回显试点数据（预览 / 上传这类非关键通道）。没有新帧类型，帧表
//! 三处对齐的事不牵扯到这里。
//!
//! 边界：ALPN 专用值、不开 0-RTT、不做 WebTransport、不做连接迁移。握手 3 秒没完成
//! 就用应用错误码关连接，让客户端回落 WSS——服务端不改 WSS 行为，回落发生在客户端。
//! 不开 `QUIC_PILOT` 时一行 socket 都不绑；绑 UDP 失败只由调用方打告警。

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use dsh_relay_protocol::{encode_frame, t, DecodeOutcome, FrameDecoder, Payload};
use quinn::VarInt;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::config::Config;
use crate::tunnel::log;

/// 试点专用 ALPN。客户端不报这个值就握手不上，不会误连到别的 QUIC 服务。
pub const ALPN: &[u8] = b"dsh-quic-pilot/1";

/// 首条流完成注册的最后期限。超时关连接，客户端据此回落 WSS。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// 注册帧的最大字节数（含帧头）。
const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
/// 一条试点数据流的最大回显字节数；超了断开这一条，不碰连接上的其它流。
const MAX_PILOT_STREAM_BYTES: usize = 8 * 1024 * 1024;
/// 实例号长度上限，与 WSS 注册帧同一道防滥用闸。
const MAX_INSTANCE_ID_BYTES: usize = 128;
/// 应用层关闭码：客户端看到它就回落到 WSS，不再重试 QUIC。
const FALLBACK_ERROR: u32 = 0x5155_4943;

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

/// 一条连接：首条流注册握手，后续流只回显试点数据。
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
    match handshake {
        Ok(Ok(instance_id)) => {
            metrics.registrations.fetch_add(1, Ordering::Relaxed);
            log(format!("quic pilot registered instance={instance_id}"));
            metrics.note("registered");
        }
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
    }

    loop {
        let (mut send, mut recv) = match connection.accept_bi().await {
            Ok(streams) => streams,
            Err(error) => {
                log(format!("quic pilot 连接结束：{error}"));
                break;
            }
        };
        metrics.streams.fetch_add(1, Ordering::Relaxed);
        match recv.read_to_end(MAX_PILOT_STREAM_BYTES).await {
            Ok(data) => {
                if let Err(error) = send.write_all(&data).await {
                    metrics.errors.fetch_add(1, Ordering::Relaxed);
                    log(format!("quic pilot 数据流写回失败：{error}"));
                }
                if let Err(error) = send.finish() {
                    metrics.errors.fetch_add(1, Ordering::Relaxed);
                    log(format!("quic pilot 数据流收尾失败：{error}"));
                }
                metrics.note("stream");
            }
            Err(error) => {
                metrics.errors.fetch_add(1, Ordering::Relaxed);
                log(format!("quic pilot 数据流读失败：{error}"));
                metrics.note("stream error");
                break;
            }
        }
    }
}

/// 首条流必须是 id=0 的 `register` 帧，回一条 id=0 的 `registered` 帧。
/// 帧类型与注册密钥语义照搬 WSS，不新增帧类型，也不往 WSS 的隧道表登记。
async fn register_on_first_stream(
    connection: &quinn::Connection,
    config: &Config,
) -> Result<String, String> {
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
    // 与 WSS 同一个 registerSecret 语义：没配放行并标 none，配了必须逐字节相同。
    let presented = request
        .get("secret")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let tunnel_auth = match config.tunnel_register_secret.as_deref() {
        None => "none",
        Some(expected) if constant_time_eq(presented.as_bytes(), expected.as_bytes()) => "secret",
        Some(_) => return Err("注册密钥不匹配".to_string()),
    };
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
    Ok(instance_id)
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

    /// 一个 quinn 客户端：首条流完成注册握手，第二条流把一个数据来回。
    #[tokio::test]
    async fn quinn_client_registers_and_round_trips_one_data_stream() {
        let dir = std::env::temp_dir().join(format!("dsh-quic-pilot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pem, cert) = cert_pem_in(&dir);

        let mut config = Config::default();
        config.quic_pilot = true;
        config.quic_cert_path = Some(pem.to_string_lossy().into_owned());
        config.port = 0;
        let handle = start(Arc::new(config)).unwrap().expect("显式开试点就该监听");

        let client = client_endpoint(cert);
        let connection = client
            .connect(handle.addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        // 首条流：复用现有 register / registered 帧，带实例号与 secret 语义。
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let register = encode_frame(
            t::REGISTER,
            0,
            &Payload::Json(r#"{"instanceId":"quic-pilot-test","secret":""}"#.to_string()),
        );
        send.write_all(&register).await.unwrap();
        send.finish().unwrap();
        let ack_bytes = recv.read_to_end(MAX_HANDSHAKE_BYTES).await.unwrap();
        let mut decoder = FrameDecoder::new(MAX_HANDSHAKE_BYTES);
        let mut registered = None;
        decoder.push(&ack_bytes, |frame| {
            if frame.frame_type == t::REGISTERED {
                registered = Some(frame.payload.to_vec());
            }
        });
        let ack: serde_json::Value =
            serde_json::from_slice(&registered.expect("必须回 registered 帧")).unwrap();
        assert_eq!(ack["ok"], true);
        assert_eq!(ack["tunnelAuth"], "none");

        // 第二条流：试点数据回显。
        let payload = b"quic pilot preview payload";
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(payload).await.unwrap();
        send.finish().unwrap();
        let echoed = recv.read_to_end(MAX_PILOT_STREAM_BYTES).await.unwrap();
        assert_eq!(echoed, payload);

        let (registrations, fallbacks, streams, errors) = handle.metrics.snapshot();
        assert_eq!(registrations, 1, "只有一条流做过注册");
        assert_eq!(fallbacks, 0, "握手成功不该记回退");
        assert_eq!(streams, 1, "只有一条试点数据流");
        assert_eq!(errors, 0);

        connection.close(VarInt::from_u32(0), b"test done");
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
