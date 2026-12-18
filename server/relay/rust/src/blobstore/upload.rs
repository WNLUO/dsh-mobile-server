//! 每条宿主隧道串行接收有界 blob 分片，写盘确认不阻塞隧道分发。
//! 片间空闲不再回收上传：已 fsync 的 offset 与临时文件留到创建时刻起算的过期时间。
//! creds-only（空 cipher）投放回一条带 `credsOnly` 的回执：宿主据此认出 miss（TTL 收了 /
//! 中转重启过）并清掉已推指纹，下一轮重推正文。
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use dsh_relay_protocol::t;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{BlobStore, Cred, KNOWN_SCOPES, MAX_CREDS};
use crate::tunnel::Tunnel;

pub const MAX_CHUNK_BYTES: usize = 48 * 1024;
pub type Command = (u8, u32, Vec<u8>);

/// 保留的临时上传从创建时刻起最多活这么久；片间空闲不触发回收。
const BLOB_TTL: Duration = Duration::from_secs(30 * 60);
/// 与收片独立的清扫节拍：只按创建时刻起算的过期时间清理。
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

struct PendingUpload {
    id: u32,
    scope: String,
    key: String,
    creds: Vec<Cred>,
    total: usize,
    offset: usize,
    path: PathBuf,
    file: std::fs::File,
    /// 最终片已校验并提交发布；这份只留给查询回报 done，不再等后续片。
    done: bool,
    expires_at: Instant,
}

impl PendingUpload {
    fn expired(&self, now: Instant) -> bool { now >= self.expires_at }
}

impl Drop for PendingUpload {
    fn drop(&mut self) {
        // 提交成功后临时文件已改名成正式 blob，路径清空，别把正式 blob 删掉。
        if !self.path.as_os_str().is_empty() { let _ = std::fs::remove_file(&self.path); }
    }
}

pub fn spawn(store: Arc<BlobStore>, tunnel: Weak<Tunnel>) -> mpsc::Sender<Command> {
    spawn_with_config(store, tunnel, BLOB_TTL, SWEEP_INTERVAL)
}

fn spawn_with_config(
    store: Arc<BlobStore>,
    tunnel: Weak<Tunnel>,
    ttl: Duration,
    interval: Duration,
) -> mpsc::Sender<Command> {
    let (tx, mut rx) = mpsc::channel::<Command>(2);
    tokio::spawn(async move {
        let mut pending: Option<PendingUpload> = None;
        let mut sweep = tokio::time::interval(interval);
        sweep.tick().await; // 首拍立即完成，之后按间隔走
        loop {
            let command = tokio::select! {
                command = rx.recv() => match command { Some(command) => command, None => break },
                _ = sweep.tick() => {
                    if pending.as_ref().map(|upload| upload.expired(Instant::now())).unwrap_or(false) {
                        let old = pending.take();
                        let _ = tokio::task::spawn_blocking(move || drop(old)).await;
                    }
                    continue;
                }
            };
            let Some(tunnel) = tunnel.upgrade() else { break };
            if tunnel.is_closed() { break; }
            let Some(instance) = tunnel.instance_id() else { continue };
            let worker_store = store.clone();
            let worker_tunnel = tunnel.clone();
            let (kind, id, payload) = command;
            let result = tokio::task::spawn_blocking(move || {
                let mut pending = pending;
                if worker_tunnel.is_closed() { return (pending, None); }
                let value: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
                let ack = if kind == t::BLOB_OFFSET_QUERY {
                    Some(query_response(&pending))
                } else if kind == t::BLOB_DELETE {
                    delete(&worker_store, &instance, &value, &mut pending);
                    None
                } else if id == 0 {
                    legacy_put(&worker_store, &instance, &value)
                } else if creds_only_frame(&value) {
                    // 新宿主给 creds-only 用自己的 id（中转把 blobPut 按 id≠0 的回执路由回
                    // 上传机），空 cipher + 任意 id 就是「只换元数据、要一条回执」。
                    Some(creds_only_ack(&worker_store, &instance, &value))
                } else {
                    Some(match receive(&worker_store, &worker_tunnel, &instance, id, &value, &mut pending, ttl) {
                        Ok((offset, done)) => json!({"ok":true,"nextOffset":offset,"done":done}),
                        Err(error) => json!({"ok":false,"nextOffset":0,"done":false,"error":error}),
                    })
                };
                (pending, ack)
            }).await;
            match result {
                Ok((next, ack)) => {
                    pending = next;
                    if !tunnel.is_closed() {
                        if let Some(ack) = ack {
                            // 回执也是有界发送：满水位时留在此worker等待，不能静默丢掉已落盘进度。
                            // 发不出去只是这一回执丢了，pending 仍在，下次查询照常拿得到。
                            let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
                            let body = ack.to_string();
                            while !tunnel.send_json(t::BLOB_PUT, id as u64, &body) {
                                if tunnel.is_closed() || tokio::time::Instant::now() >= deadline { break; }
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        }
                    }
                }
                Err(error) => {
                    pending = None;
                    tunnel.send_json(t::BLOB_PUT, id as u64, &json!({"ok":false,"nextOffset":0,"done":false,"error":format!("blob worker failed: {error}")}).to_string());
                }
            }
        }
        let _ = tokio::task::spawn_blocking(move || drop(pending)).await;
    });
    tx
}

/// 查询回执借用分片回执的帧型（宿主现有分发只认 blobPut），用 query:true 区分。
fn query_response(pending: &Option<PendingUpload>) -> Value {
    match pending {
        Some(upload) => json!({
            "query": true,
            "ok": true,
            "id": upload.id,
            "scope": upload.scope,
            "key": upload.key,
            "offset": upload.offset,
            "total": upload.total,
            "done": upload.done,
        }),
        None => json!({"query": true, "ok": false, "error": "no blob upload in progress"}),
    }
}

fn cipher(value: &Value) -> Result<Vec<u8>, String> {
    let raw = value.get("cipher").and_then(Value::as_str).ok_or("missing cipher")?;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw.trim())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(raw.trim()))
        .map_err(|_| "invalid cipher encoding".to_string())
}

fn metadata(value: &Value) -> Result<(String, String, Vec<Cred>), String> {
    let scope = value.get("scope").and_then(Value::as_str).unwrap_or("").trim();
    let key = value.get("key").and_then(Value::as_str).unwrap_or("").trim();
    let creds = crate::proxy::parse_creds(value.get("creds"));
    if !KNOWN_SCOPES.contains(&scope) || key.is_empty() || creds.is_empty() || creds.len() > MAX_CREDS {
        return Err("invalid blob metadata".into());
    }
    Ok((scope.to_string(), key.to_string(), creds))
}

fn number(value: &Value, key: &str) -> Result<usize, String> {
    value.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| format!("invalid {key}"))
}

fn receive(
    store: &BlobStore,
    tunnel: &Tunnel,
    instance: &str,
    id: u32,
    value: &Value,
    pending: &mut Option<PendingUpload>,
    ttl: Duration,
) -> Result<(usize, bool), String> {
    // 已发布的记录只供查询回报 done；再有新片一律按新一轮从零建临时文件。
    if pending.as_ref().map(|upload| upload.done).unwrap_or(false) { *pending = None; }
    let offset = number(value, "offset")?;
    let total = number(value, "total")?;
    let final_chunk = value.get("final").and_then(Value::as_bool).ok_or("missing final")?;
    let bytes = cipher(value)?;
    let end = offset.checked_add(bytes.len()).ok_or("offset overflow")?;
    if total == 0 || total > store.max_blob_bytes.min(store.max_per_instance_bytes).min(store.max_total_bytes)
        || bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES || end > total || final_chunk != (end == total) {
        return Err("invalid blob chunk bounds".into());
    }
    // 上一轮回执丢失后，新id从零重推可替换旧临时上传，不必先失败一整轮。
    if offset == 0 && pending.as_ref().map(|upload| upload.id != id).unwrap_or(false) { *pending = None; }
    if pending.is_none() {
        if offset != 0 { return Err("blob upload must start at zero".into()); }
        let (scope, key, creds) = metadata(value)?;
        let dir = store.dir_for(instance);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}.upload.{}.tmp", BlobStore::hash_for(&scope, &key), super::next_seq()));
        let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        *pending = Some(PendingUpload {
            id, scope, key, creds, total, offset: 0, path, file,
            done: false, expires_at: Instant::now() + ttl,
        });
    }
    {
        let upload = pending.as_mut().ok_or("missing upload")?;
        if upload.id != id || upload.total != total || upload.offset != offset {
            return Err("blob upload id or offset mismatch".into());
        }
        upload.file.write_all(&bytes).and_then(|_| upload.file.sync_data()).map_err(|e| e.to_string())?;
        upload.offset = end;
    }
    if final_chunk {
        if tunnel.is_closed() { return Err("tunnel closed".into()); }
        {
            let upload = pending.as_ref().ok_or("missing upload")?;
            if !store.commit_upload(instance, &upload.scope, &upload.key, &upload.path, total, upload.creds.clone()) {
                return Err("blob commit rejected".into());
            }
        }
        let upload = pending.as_mut().ok_or("missing upload")?;
        upload.done = true;
        upload.path = PathBuf::new(); // 临时文件已改名成正式 blob，别让 Drop 删掉
    }
    Ok((end, final_chunk))
}

/// id=0 的旧协议投放：整包密文照旧存下、不回执；空密文是 creds-only 续期，要回执。
///
/// creds-only（`cipher` 空串）回一条带 `credsOnly` 的回执，宿主据此判断那条 blob 还在不在：
/// 目标不在（被 TTL 收了、中转重启过、实例被清）时回 `ok:false` + `miss:true`，宿主清掉
/// 已推指纹、下一轮重推正文。没有这条回执，续期就只是一厢情愿地发一帧，存不上也永远不知道。
fn legacy_put(store: &BlobStore, instance: &str, value: &Value) -> Option<Value> {
    if creds_only_frame(value) {
        return Some(creds_only_ack(store, instance, value));
    }
    let Ok((scope, key, creds)) = metadata(value) else { return None };
    let Ok(bytes) = cipher(value) else { return None };
    if !store.put(instance, &scope, &key, &bytes, creds) {
        crate::tunnel::log(format!("blob put rejected instance={instance} scope={scope} bytes={}", bytes.len()));
    }
    None
}

/// 这一帧是不是 creds-only（空 `cipher`）。认不出 cipher 字段的一律按整包投放处理。
fn creds_only_frame(value: &Value) -> bool {
    value
        .get("cipher")
        .and_then(Value::as_str)
        .map(|raw| raw.trim().is_empty())
        .unwrap_or(false)
}

/// creds-only 的回执。目标不在或写盘失败都算 `miss`：两种情况宿主都该重推正文。
fn creds_only_ack(store: &BlobStore, instance: &str, value: &Value) -> Value {
    let kept = match metadata(value) {
        Ok((scope, key, creds)) => {
            let kept = store.put(instance, &scope, &key, b"", creds);
            if !kept {
                crate::tunnel::log(format!(
                    "blob creds only missed instance={instance} scope={scope} key={key}"
                ));
            }
            kept
        }
        Err(_) => {
            // 也不能让宿主干等一条永远不来的回执。
            crate::tunnel::log(format!("blob creds only rejected instance={instance}: invalid metadata"));
            false
        }
    };
    json!({"ok": kept, "credsOnly": true, "miss": !kept})
}

fn delete(store: &BlobStore, instance: &str, value: &Value, pending: &mut Option<PendingUpload>) {
    let scope = value.get("scope").and_then(Value::as_str).unwrap_or("").trim();
    let mut keys = Vec::new();
    if let Some(key) = value.get("key").and_then(Value::as_str) { keys.push(key.to_string()); }
    if let Some(list) = value.get("keys").and_then(Value::as_array) {
        keys.extend(list.iter().filter_map(Value::as_str).map(str::to_string));
    }
    if pending.as_ref().map(|p| p.scope == scope && keys.contains(&p.key)).unwrap_or(false) { *pending = None; }
    for key in keys { store.delete(instance, scope, key.trim()); }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TTL: Duration = Duration::from_secs(30 * 60);

    fn setup() -> (Arc<BlobStore>, Arc<Tunnel>, tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>) {
        let root = std::env::temp_dir().join(format!("dsh-blob-upload-{}", uuid::Uuid::new_v4()));
        let store = Arc::new(BlobStore::new(root, 1024, 4096, 8192, 3600).unwrap());
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let tunnel = Tunnel::new(tx);
        assert!(tunnel.bind_instance("instance"));
        (store, tunnel, rx)
    }

    fn chunk(offset: usize, total: usize, final_chunk: bool, bytes: &[u8]) -> Value {
        json!({"scope":"messages","key":"session","creds":[super::super::hex_of(&super::super::sha256_bytes(b"device"))],
            "offset":offset,"total":total,"final":final_chunk,
            "cipher":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)})
    }

    async fn read_ack(replies: &mut tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>) -> Value {
        let reply = replies.recv().await.unwrap().into_data();
        let mut decoder = dsh_relay_protocol::FrameDecoder::new(128 * 1024);
        let mut value = None;
        decoder.push(&reply, |frame| { value = Some(serde_json::from_slice::<Value>(frame.payload).unwrap()); });
        value.expect("worker 回执必须是一帧 JSON")
    }

    async fn read_ack_with_id(replies: &mut tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>) -> (u32, Value) {
        let reply = replies.recv().await.unwrap().into_data();
        let mut decoder = dsh_relay_protocol::FrameDecoder::new(128 * 1024);
        let mut value = None;
        decoder.push(&reply, |frame| { value = Some((frame.id, serde_json::from_slice::<Value>(frame.payload).unwrap())); });
        value.expect("worker 回执必须是一帧 JSON")
    }

    fn upload_tmp_count(store: &BlobStore) -> usize {
        std::fs::read_dir(store.dir_for("instance")).map(|entries| entries.filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".upload.")).count()).unwrap_or(0)
    }

    #[test]
    fn partial_upload_keeps_old_blob_then_final_publishes_complete_bytes() {
        let (store, tunnel, _rx) = setup();
        let cred = Cred { hash: super::super::sha256_bytes(b"device"), expires_at: 0 };
        assert!(store.put("instance", "messages", "session", b"old", vec![cred]));
        let mut pending = None;
        assert_eq!(receive(&store, &tunnel, "instance", 7, &chunk(0, 6, false, b"abc"), &mut pending, TEST_TTL).unwrap(), (3, false));
        assert_eq!(store.get("instance", "messages", "session", b"device").unwrap(), b"old");
        let continuation = json!({"offset":3,"total":6,"final":true,"cipher":"ZGVm"});
        assert_eq!(receive(&store, &tunnel, "instance", 7, &continuation, &mut pending, TEST_TTL).unwrap(), (6, true));
        assert!(pending.as_ref().unwrap().done, "发布后留下 done 记录供查询");
        assert_eq!(store.get("instance", "messages", "session", b"device").unwrap(), b"abcdef");
        let reloaded = BlobStore::new(store.root.clone(), 1024, 4096, 8192, 3600).unwrap();
        assert_eq!(reloaded.get("instance", "messages", "session", b"device").unwrap(), b"abcdef");
    }

    #[test]
    fn invalid_offset_empty_tail_and_abandoned_upload_do_not_publish() {
        let (store, tunnel, _rx) = setup();
        let mut pending = None;
        assert!(receive(&store, &tunnel, "instance", 1, &chunk(0, 6, false, b"abc"), &mut pending, TEST_TTL).is_ok());
        let temporary = pending.as_ref().unwrap().path.clone();
        assert!(temporary.exists());
        assert!(receive(&store, &tunnel, "instance", 1, &chunk(2, 6, true, b"defg"), &mut pending, TEST_TTL).is_err());
        assert!(receive(&store, &tunnel, "instance", 1, &chunk(3, 3, true, b""), &mut pending, TEST_TTL).is_err());
        drop(pending.take());
        assert!(!temporary.exists());
        assert!(store.get("instance", "messages", "session", b"device").is_none());
    }

    #[test]
    fn query_reflects_fsynced_offset_without_any_ack() {
        let (store, tunnel, _rx) = setup();
        let mut pending = None;
        assert_eq!(receive(&store, &tunnel, "instance", 7, &chunk(0, 6, false, b"abc"), &mut pending, TEST_TTL).unwrap(), (3, false));
        let query = query_response(&pending);
        assert_eq!(query["query"], true);
        assert_eq!(query["ok"], true);
        assert_eq!(query["offset"], 3, "落盘进度不依赖回执是否发出");
        assert_eq!(query["done"], false);
    }

    #[test]
    fn expiry_is_measured_from_creation_not_last_chunk() {
        let (store, tunnel, _rx) = setup();
        let mut pending = None;
        receive(&store, &tunnel, "instance", 7, &chunk(0, 6, false, b"abc"), &mut pending, TEST_TTL).unwrap();
        let deadline = pending.as_ref().unwrap().expires_at;
        assert!(!pending.as_ref().unwrap().expired(deadline - Duration::from_secs(1)));
        assert!(pending.as_ref().unwrap().expired(deadline + Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn query_after_idle_returns_offset_and_resume_publishes() {
        let (store, tunnel, mut replies) = setup();
        let sender = spawn_with_config(store.clone(), Arc::downgrade(&tunnel), TEST_TTL, Duration::from_millis(10));
        sender.send((t::BLOB_PUT, 8, chunk(0, 6, false, b"abc").to_string().into_bytes())).await.unwrap();
        assert_eq!(read_ack(&mut replies).await["nextOffset"], 3);
        // 片间空闲跨过几个清扫拍，未到期的进度不能被回收。
        tokio::time::sleep(Duration::from_millis(60)).await;
        sender.send((t::BLOB_OFFSET_QUERY, 777, b"{}".to_vec())).await.unwrap();
        let query = read_ack(&mut replies).await;
        assert_eq!(query["query"], true);
        assert_eq!(query["ok"], true);
        assert_eq!(query["offset"], 3);
        assert_eq!(query["total"], 6);
        assert_eq!(query["done"], false);
        assert_eq!(query["id"], 8, "续传必须复用保留的上传 id");
        // 按回执的 id 与 offset 续传，完成发布。
        let continuation = json!({"offset":3,"total":6,"final":true,"cipher":"ZGVm"});
        sender.send((t::BLOB_PUT, 8, continuation.to_string().into_bytes())).await.unwrap();
        let ack = read_ack(&mut replies).await;
        assert_eq!(ack["nextOffset"], 6);
        assert_eq!(ack["done"], true);
        assert_eq!(store.get("instance", "messages", "session", b"device").unwrap(), b"abcdef");
        // 完成后再查询，回报 done 表明上一份已发布（新一轮仍由宿主从零开始）。
        sender.send((t::BLOB_OFFSET_QUERY, 778, b"{}".to_vec())).await.unwrap();
        let query = read_ack(&mut replies).await;
        assert_eq!(query["done"], true);
        assert_eq!(query["offset"], 6);
        drop(sender);
    }

    #[tokio::test]
    async fn query_without_upload_reports_no_in_progress_upload() {
        let (store, tunnel, mut replies) = setup();
        let sender = spawn_with_config(store, Arc::downgrade(&tunnel), TEST_TTL, Duration::from_millis(10));
        sender.send((t::BLOB_OFFSET_QUERY, 5, b"{}".to_vec())).await.unwrap();
        let query = read_ack(&mut replies).await;
        assert_eq!(query["query"], true);
        assert_eq!(query["ok"], false);
        assert_eq!(query["error"], "no blob upload in progress");
        drop(sender);
    }

    #[tokio::test]
    async fn expired_upload_is_swept_even_while_idle() {
        let (store, tunnel, mut replies) = setup();
        let sender = spawn_with_config(store.clone(), Arc::downgrade(&tunnel), Duration::from_millis(40), Duration::from_millis(10));
        sender.send((t::BLOB_PUT, 9, chunk(0, 6, false, b"abc").to_string().into_bytes())).await.unwrap();
        assert_eq!(read_ack(&mut replies).await["nextOffset"], 3);
        assert_eq!(upload_tmp_count(&store), 1);
        tokio::time::sleep(Duration::from_millis(120)).await; // 超过创建时刻起算的 TTL
        sender.send((t::BLOB_OFFSET_QUERY, 6, b"{}".to_vec())).await.unwrap();
        let query = read_ack(&mut replies).await;
        assert_eq!(query["ok"], false, "过期临时上传必须被清扫");
        assert_eq!(upload_tmp_count(&store), 0, "磁盘连续前缀也要删掉");
        drop(sender);
    }

    /// creds-only（空 cipher）投放要有回执：目标不在回 miss，宿主下一轮重推正文；整包投放不回。
    #[tokio::test]
    async fn creds_only_id_zero_answers_miss_then_success() {
        let (store, tunnel, mut replies) = setup();
        let cred = Cred { hash: super::super::sha256_bytes(b"device"), expires_at: 0 };
        let hex = super::super::hex_of(&cred.hash);
        let sender = spawn_with_config(store.clone(), Arc::downgrade(&tunnel), TEST_TTL, Duration::from_millis(10));
        let creds_only = json!({"scope":"messages","key":"session","creds":[hex.clone()],"cipher":""});
        sender.send((t::BLOB_PUT, 0, creds_only.to_string().into_bytes())).await.unwrap();
        assert_eq!(
            read_ack(&mut replies).await,
            json!({"ok": false, "credsOnly": true, "miss": true}),
            "目标不在必须明说 miss，否则宿主永远不知道正文该重推"
        );
        // 先落一份正文，同一条续期帧就该成功，且不动已落盘的密文。
        assert!(store.put("instance", "messages", "session", b"payload", vec![cred]));
        sender.send((t::BLOB_PUT, 0, creds_only.to_string().into_bytes())).await.unwrap();
        assert_eq!(read_ack(&mut replies).await, json!({"ok": true, "credsOnly": true, "miss": false}));
        assert_eq!(store.get("instance", "messages", "session", b"device").unwrap(), b"payload");
        // id=0 的整包投放是旧协议：照旧没有回执（老宿主不等，回一条只是噪声）。
        sender.send((t::BLOB_PUT, 0, chunk(0, 6, true, b"abc").to_string().into_bytes())).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(80), replies.recv()).await.is_err(),
            "整包 id=0 投放不该回执"
        );
        assert_eq!(store.get("instance", "messages", "session", b"device").unwrap(), b"abc");
        // 新宿主用非零 id 发 creds-only：回执按同一个 id 回去（中转只把 id≠0 的回执路由给上传机）。
        sender.send((t::BLOB_PUT, 9, creds_only.to_string().into_bytes())).await.unwrap();
        let (id, ack) = read_ack_with_id(&mut replies).await;
        assert_eq!(id, 9);
        assert_eq!(ack, json!({"ok": true, "credsOnly": true, "miss": false}));
        drop(sender);
    }

    /// 元数据不合法的 creds-only 也要回 miss：不能让宿主等一条永远不来的回执。
    #[test]
    fn malformed_creds_only_frame_still_answers() {
        let (store, _tunnel, _rx) = setup();
        let ack = legacy_put(
            &store,
            "instance",
            &json!({"scope":"settings","key":"session","creds":[],"cipher":""}),
        );
        assert_eq!(ack, Some(json!({"ok": false, "credsOnly": true, "miss": true})));
    }

    #[tokio::test]
    async fn illegal_chunk_returns_error_without_advancing_offset() {
        let (store, tunnel, mut replies) = setup();
        let sender = spawn_with_config(store, Arc::downgrade(&tunnel), TEST_TTL, Duration::from_millis(10));
        sender.send((t::BLOB_PUT, 11, chunk(0, 6, false, b"abc").to_string().into_bytes())).await.unwrap();
        assert_eq!(read_ack(&mut replies).await["nextOffset"], 3);
        // 期望 offset=3 却发 4：拒绝，且不能推进或丢掉已落盘进度。
        sender.send((t::BLOB_PUT, 11, chunk(4, 6, true, b"de").to_string().into_bytes())).await.unwrap();
        let error = read_ack(&mut replies).await;
        assert_eq!(error["ok"], false);
        sender.send((t::BLOB_OFFSET_QUERY, 12, b"{}".to_vec())).await.unwrap();
        let query = read_ack(&mut replies).await;
        assert_eq!(query["offset"], 3);
        assert_eq!(query["done"], false);
        drop(sender);
    }

    #[tokio::test]
    async fn worker_acknowledges_only_written_progress_and_cleans_on_close() {
        let (store, tunnel, mut replies) = setup();
        let sender = spawn(store.clone(), Arc::downgrade(&tunnel));
        sender.send((t::BLOB_PUT, 8, chunk(0, 6, false, b"abc").to_string().into_bytes())).await.unwrap();
        let reply = replies.recv().await.unwrap();
        let mut decoder = dsh_relay_protocol::FrameDecoder::new(128 * 1024);
        let mut ack = None;
        decoder.push(&reply.into_data(), |frame| { ack = Some(serde_json::from_slice::<Value>(frame.payload).unwrap()); });
        assert_eq!(ack.as_ref().unwrap(), &json!({"ok":true,"nextOffset":3,"done":false}));
        assert_eq!(store.stats().0, 0);
        // 非法后片必须失败但保留已落盘进度，旧id不影响HTTP/WS pending。
        sender.send((t::BLOB_PUT, 8, chunk(4, 6, true, b"de").to_string().into_bytes())).await.unwrap();
        let reply = replies.recv().await.unwrap();
        decoder.push(&reply.into_data(), |frame| { ack = Some(serde_json::from_slice::<Value>(frame.payload).unwrap()); });
        assert_eq!(ack.as_ref().unwrap()["ok"], false);
        assert_eq!(ack.as_ref().unwrap()["nextOffset"], 0);
        assert!(tunnel.pending.lock().unwrap().is_empty());
        tunnel.mark_closed();
        drop(sender);
    }
}
