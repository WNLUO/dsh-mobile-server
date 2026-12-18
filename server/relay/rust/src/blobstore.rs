// 2026-12-18：TTL 改按「最近访问」算：读成功、宿主重推（含 creds-only）都刷新；
// 过期读与鉴权失败分开记账，不再统一记成 blob auth failed。
//! 管理加密历史 blob 的落盘、容量与设备凭据访问。
//!
//! 电脑侧用一把实例历史密钥（HK）把会话正文/文件封成密文 blob，经隧道推到这里；
//! 手机离线时来拉密文，用自己那份 HK 解开。**中转不持钥、不解密**：这一层只认识
//! `(instance, scope, key)`、一段 `bytes` 和一串凭据摘要，正文原样落盘、原样取回。
//!
//! 落盘在 `data_dir/blobs/`：`<sha256(instance)>/<sha256(scope|key)>.blob`，旁边一份
//! `.meta` 明文记录 instance、scope、key、updated_at 与凭据摘要，供重启重建索引。
//! 正文是密文；目录名哈希不隐藏这份元数据里的实例、会话和文件标识。
//!
//! **写盘是「临时文件 + 原子 rename」**：先写同目录下的 `<hash>.blob.<seq>.tmp` 再
//! rename 成目标名，`.meta` 在正文就位之后写。这样同一 key 并发写时，读到的要么是
//! 旧的完整正文、要么是新的完整正文，不会拿到写了一半的字节；进程在两步之间被杀掉，
//! 留下的也只是孤儿 `.tmp`（下次启动清掉）或「有正文没 meta」的孤儿 `.blob`。
//!
//! 预算是三道闸：单 blob、每实例总量、全局总量；优先淘汰写入实例自己的旧条目。
//! TTL 是**最近一次访问**之后的空闲时长，不是落地时刻：读成功会把它推到现在，宿主重推
//! （包括只换凭据那一轮）也会。判据有两道——读时直接按 `updated_at` 判过期（不依赖清理
//! 跑过），盘上垃圾则由节流的清理定期收掉。
//!
//! 为什么不能按落地时刻算：宿主按内容指纹增量推，静置会话的指纹不变就不会重推，于是
//! 「下一次宿主推 blob 会补回来」对这类会话并不成立；只按写入时间判 TTL 会让一台连续运行
//! 超过 `BLOB_TTL_SECONDS` 的宿主把那段时间没动过的会话离线历史整段丢掉。按访问时间算之后，
//! 只要这段时间里手机读过一次（或宿主重推过一轮凭据），条目就继续留着。

pub mod upload;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// scope 白名单。中转只认这两档，别的值当非法帧丢掉（拉取路径用同一份判据）。
pub const SCOPE_MESSAGES: &str = "messages";
pub const SCOPE_FILE: &str = "file";
const KNOWN_SCOPES: [&str; 2] = [SCOPE_MESSAGES, SCOPE_FILE];

/// 读不到一条 blob 的三种原因。
///
/// 对手机一律回同一个 404（不给扫描器区分），但日志要分开：`Expired` 说的是「这条静置
/// 太久被 TTL 收了」，不是凭据不对——混在一起记成 `blob auth failed` 会把排查方向带偏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// 索引里没有这条。
    Absent,
    /// 有这条，但距最近一次访问已经超过 TTL。
    Expired,
    /// 有这条也没过期，但出示的凭据对不上（或凭据自己过期了）。
    Unauthorized,
}

/// 一条 blob 最多带多少条设备凭据摘要。
///
/// 与镜像那份（`mirror::MAX_CREDS`）取同一个数，也就是插件 `activeDigests` 的上限：
/// 宿主一趟最多报这么多条摘要，中转这边收窄成更小的数会让凭据多的实例整条 blob 被拒——
/// 而 `blobPut` 没有回执，现场表现是「这台机器永远存不上离线历史」且没有任何提示。
const MAX_CREDS: usize = 200;

/// 两次过期清理之间至少隔这么久（毫秒）。清理晚一分钟没有后果：读时另有 TTL 判据。
const SWEEP_INTERVAL_MS: u64 = 60_000;

/// 一条设备凭据摘要：`sha256(凭据原文)` + 过期时刻（毫秒）。
///
/// 形状与 `mirror` 里那份 `(hash, expiresAt)` 同一口径：`expires_at == 0` 表示
/// 「没有这个字段的旧条目」，按不过期处理，只到 blob 自己的 TTL 为止。
#[derive(Debug, Clone)]
pub struct Cred {
    pub hash: [u8; 32],
    pub expires_at: i64,
}

impl Cred {
    /// 到 `now_ms` 这一刻还有效吗。
    fn valid_at(&self, now_ms: i64) -> bool {
        crate::mirror::credential_not_expired(self.expires_at, now_ms)
    }
}

/// 内存索引里一条 blob 的元数据。正文不在内存里。
#[derive(Debug, Clone)]
struct Meta {
    bytes: usize,
    /// 最近一次写入或命中的时刻（毫秒）：预算淘汰按它排新旧，TTL 按它算空闲时长。
    updated_at: u64,
    /// 插入序号，`updated_at` 撞同一毫秒时用来稳定淘汰顺序。
    seq: u64,
    /// 本实例已签发设备凭据的 sha256 摘要（带各自的过期时刻）。
    creds: Vec<Cred>,
}

/// 索引键：`(instance, scope, key)`。
type BlobKey = (String, String, String);

/// 自增序号，只用于同一毫秒内的稳定排序。
static SEQ: AtomicU64 = AtomicU64::new(1);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 把 64 位十六进制字符串解成 32 字节摘要；形状不对返回 `None`（整条丢弃）。
pub fn decode_hex32(raw: &str) -> Option<[u8; 32]> {
    let raw = raw.trim();
    if raw.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in raw.as_bytes().chunks(2).enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// 只存不读的 blob 仓库。
pub struct BlobStore {
    root: PathBuf,
    io_lock: Mutex<()>,
    max_blob_bytes: usize,
    max_per_instance_bytes: usize,
    max_total_bytes: usize,
    ttl_ms: u64,
    index: Mutex<HashMap<BlobKey, Meta>>,
    /// 累计淘汰条数（预算淘汰 + TTL 过期）。`/status` 报这个数。
    evicted: AtomicU64,
    /// 上一次过期清理的时刻（毫秒），用来节流。
    last_sweep_ms: AtomicU64,
}

impl BlobStore {
    /// `ttl_seconds` 转成毫秒。目录不存在会建好；已有的盘上记录会被扫进内存索引。
    pub fn new(
        root: PathBuf,
        max_blob_bytes: usize,
        max_per_instance_bytes: usize,
        max_total_bytes: usize,
        ttl_seconds: u64,
    ) -> std::io::Result<Self> {
        Self::build(
            root,
            max_blob_bytes,
            max_per_instance_bytes,
            max_total_bytes,
            ttl_seconds.saturating_mul(1000),
        )
    }

    fn build(
        root: PathBuf,
        max_blob_bytes: usize,
        max_per_instance_bytes: usize,
        max_total_bytes: usize,
        ttl_ms: u64,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(&root)?;
        let store = Self {
            root,
            io_lock: Mutex::new(()),
            max_blob_bytes,
            max_per_instance_bytes,
            max_total_bytes,
            ttl_ms,
            index: Mutex::new(HashMap::new()),
            evicted: AtomicU64::new(0),
            last_sweep_ms: AtomicU64::new(0),
        };
        store.rebuild_index();
        // 启动时强制清一次：盘上可能留着上次运行过期的条目。
        let now = now_ms();
        store.sweep_expired(now);
        store.last_sweep_ms.store(now, Ordering::Relaxed);
        Ok(store)
    }

    fn dir_for(&self, instance: &str) -> PathBuf {
        self.root.join(hex_of(&sha256_bytes(instance.as_bytes())))
    }

    fn hash_for(scope: &str, key: &str) -> String {
        hex_of(&sha256_bytes(format!("{scope}|{key}").as_bytes()))
    }

    fn blob_path(&self, instance: &str, scope: &str, key: &str) -> PathBuf {
        self.dir_for(instance).join(format!("{}.blob", Self::hash_for(scope, key)))
    }

    fn meta_path(&self, instance: &str, scope: &str, key: &str) -> PathBuf {
        self.dir_for(instance).join(format!("{}.meta", Self::hash_for(scope, key)))
    }

    /// 把一条 blob 落盘并进索引。
    ///
    /// 返回 `false` 表示这次没收：scope 不在白名单、creds 空或超过 `MAX_CREDS` 条、单 blob
    /// 超限、写盘失败、或它自己就超过实例/全局预算。无论成败，旧的那份都保持原样
    /// （新文件走临时文件 + rename，不会写坏旧 blob）。
    ///
    /// `cipher` 为空串是**另一种操作**：只更新 creds/元数据，不动已落盘的密文
    /// （设备集合变化时宿主就用它补一轮 creds）。目标不存在时返回 `false`。
    pub fn put(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        cipher: &[u8],
        creds: Vec<Cred>,
    ) -> bool {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if instance.trim().is_empty() || !KNOWN_SCOPES.contains(&scope) || key.trim().is_empty() {
            return false;
        }
        if creds.is_empty() || creds.len() > MAX_CREDS {
            return false;
        }
        if cipher.is_empty() {
            return self.update_creds(instance, scope, key, creds);
        }
        // 单 blob 上限：超了直接拒收，保留旧的。
        if cipher.len() > self.max_blob_bytes.min(self.max_per_instance_bytes).min(self.max_total_bytes) {
            return false;
        }

        let meta = Meta {
            bytes: cipher.len(),
            updated_at: now_ms(),
            seq: next_seq(),
            creds,
        };
        if self.write_blob(instance, scope, key, cipher, &meta).is_err() {
            return false;
        }
        let blob_key = (instance.to_string(), scope.to_string(), key.to_string());
        {
            let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            index.insert(blob_key.clone(), meta);
        }
        self.maybe_sweep_expired();
        self.enforce_budgets(&blob_key)
    }

    /// 只换 creds，不动正文。`blobPut` 带空 `cipher` 时走这条。
    ///
    /// 这一轮也算宿主重推：设备集合变化时宿主用它补凭据，条目还是活的，`updated_at`
    /// 一起推到现在（否则「重配了手机」也续不上 TTL）。
    ///
    /// 目标不存在就返回 `false`：凭空造一条没有正文的 blob 没有意义，也读不出来。
    fn update_creds(&self, instance: &str, scope: &str, key: &str, creds: Vec<Cred>) -> bool {
        let blob_key = (instance.to_string(), scope.to_string(), key.to_string());
        let Some((bytes, updated_at)) = ({
            let index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            index
                .get(&blob_key)
                .map(|meta| (meta.bytes, meta.updated_at))
        }) else {
            return false;
        };
        let updated_at = now_ms().max(updated_at);
        // 小文件（几百字节）先写，落好了再更新内存索引：写失败时索引还是旧 creds。
        if self
            .write_meta(instance, scope, key, bytes, updated_at, &creds)
            .is_err()
        {
            return false;
        }
        let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
        match index.get_mut(&blob_key) {
            Some(meta) => {
                meta.creds = creds;
                meta.updated_at = updated_at;
                true
            }
            // 两次持锁之间被删掉了（blobDelete 刚好在跑）：把刚写下的那份 meta 收回去，
            // 否则盘上会留一份没有正文的孤儿。
            None => {
                let _ = std::fs::remove_file(self.meta_path(instance, scope, key));
                false
            }
        }
    }

    /// 删掉一条 blob（`blobDelete` 帧走这条）。返回索引里是否真有这一条。
    pub fn delete(&self, instance: &str, scope: &str, key: &str) -> bool {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let blob_key = (instance.to_string(), scope.to_string(), key.to_string());
        let removed = {
            let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            index.remove(&blob_key).is_some()
        };
        // 索引里没有也照删：可能是上次重启留下的孤儿文件。
        self.remove_files(&blob_key);
        removed
    }

    /// 取密文正文。出示的凭据算 sha256，与存下的摘要逐个比，命中且没过期才给。
    pub fn get(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        presented_cred: &[u8],
    ) -> Option<Vec<u8>> {
        self.fetch(instance, scope, key, presented_cred)
            .ok()
            .map(|(cipher, _)| cipher)
    }

    /// 取密文正文 + `updatedAt`（http 应答要带这个字段），读不到时带原因。
    ///
    /// **命中即续期**：`updated_at` 推到现在并落盘，于是 TTL 是「最近一次访问之后的空闲
    /// 时长」而不是「落地后多久」。宿主按内容指纹增量推，静置会话的指纹不变就不会重推，
    /// 只按落地时刻判 TTL 会让一台连续运行超过 `BLOB_TTL_SECONDS` 的宿主把那段时间没人动过
    /// 的会话离线历史整段丢掉；按访问时间算，只要这段时间里手机读过一次就继续留着。
    pub fn fetch(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        presented_cred: &[u8],
    ) -> Result<(Vec<u8>, u64), Miss> {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if presented_cred.is_empty() {
            return Err(Miss::Unauthorized);
        }
        self.maybe_sweep_expired();
        let digest = sha256_bytes(presented_cred);
        let now = now_ms();
        let blob_key = (instance.to_string(), scope.to_string(), key.to_string());
        let (updated_at, creds) = {
            let index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let Some(meta) = index.get(&blob_key) else {
                return Err(Miss::Absent);
            };
            // 读时判 TTL：清理是节流的，过期条目可能还在索引里，但绝不能再给出去。
            if self.ttl_ms > 0 && now.saturating_sub(meta.updated_at) >= self.ttl_ms {
                return Err(Miss::Expired);
            }
            let now_i64 = now as i64;
            if !meta
                .creds
                .iter()
                .any(|cred| cred.hash == digest && cred.valid_at(now_i64))
            {
                return Err(Miss::Unauthorized);
            }
            (meta.updated_at, meta.creds.clone())
        };
        let cipher = std::fs::read(self.blob_path(instance, scope, key)).map_err(|_| Miss::Absent)?;
        // 续期只影响「重启之后还算不算过期」：meta 写不进去也照旧把正文给出去，
        // 内存索引不跟着抬，下次启动仍按盘上那份旧的判——不会凭空延长 TTL。
        if now > updated_at
            && self
                .write_meta(instance, scope, key, cipher.len(), now, &creds)
                .is_ok()
        {
            if let Some(meta) = self
                .index
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&blob_key)
            {
                meta.updated_at = now;
            }
            return Ok((cipher, now));
        }
        Ok((cipher, updated_at))
    }

    /// 按一串候选凭据依次试（手机可能同时带着轮换前后的两份）。
    ///
    /// 任意一条命中就返回；全不中时给出最该说出口的原因：过期 > 凭据不对 > 没有这条。
    /// TTL 判在凭据之前，所以过期条目对每条凭据都回 `Expired`。
    pub fn fetch_with_any(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        presented: &[String],
    ) -> Result<(Vec<u8>, u64), Miss> {
        if presented.is_empty() {
            return Err(Miss::Unauthorized);
        }
        let mut reason = Miss::Absent;
        for credential in presented {
            match self.fetch(instance, scope, key, credential.as_bytes()) {
                Ok(hit) => return Ok(hit),
                Err(Miss::Unauthorized) => {
                    if reason == Miss::Absent {
                        reason = Miss::Unauthorized;
                    }
                }
                Err(Miss::Expired) => reason = Miss::Expired,
                Err(Miss::Absent) => {}
            }
        }
        Err(reason)
    }

    /// 当前索引里的 (条目数, 总字节数, 累计淘汰数)。`/status` 与测试用。
    pub fn stats(&self) -> (usize, usize, u64) {
        let index = self.index.lock().unwrap_or_else(|e| e.into_inner());
        (
            index.len(),
            index.values().map(|meta| meta.bytes).sum(),
            self.evicted.load(Ordering::Relaxed),
        )
    }

    /// 正文先落、`.meta` 后落。
    ///
    /// 两步都走「临时文件 + rename」：rename 在同一个目录内是原子的，所以同一 key
    /// 并发写时读者拿到的永远是某一次的完整正文，不会读到半截。临时文件名带序号，
    /// 并发两次写不会互相覆盖同一个 tmp。
    fn write_blob(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        cipher: &[u8],
        meta: &Meta,
    ) -> std::io::Result<()> {
        let dir = self.dir_for(instance);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(
            "{}.blob.{}.tmp",
            Self::hash_for(scope, key),
            next_seq()
        ));
        if let Err(error) = std::fs::write(&tmp, cipher) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        self.publish_file(instance, scope, key, &tmp, meta)
    }

    /// 正文与元数据都先准备好；发布失败还原旧正文，索引最后才更新。
    fn publish_file(&self, instance: &str, scope: &str, key: &str, tmp: &std::path::Path, meta: &Meta) -> std::io::Result<()> {
        std::fs::File::open(tmp)?.sync_all()?;
        let target = self.blob_path(instance, scope, key);
        let backup = target.with_extension(format!("blob.{}.tmp", next_seq()));
        let had_old = target.exists();
        if had_old { std::fs::hard_link(&target, &backup)?; }
        if let Err(error) = std::fs::rename(tmp, &target) {
            if had_old { let _ = std::fs::rename(&backup, &target); }
            let _ = std::fs::remove_file(tmp);
            return Err(error);
        }
        if let Err(error) = self.write_meta(instance, scope, key, meta.bytes, meta.updated_at, &meta.creds) {
            if had_old { let _ = std::fs::rename(&backup, &target); }
            else { let _ = std::fs::remove_file(&target); }
            return Err(error);
        }
        if had_old { let _ = std::fs::remove_file(backup); }
        Ok(())
    }

    fn commit_upload(&self, instance: &str, scope: &str, key: &str, tmp: &std::path::Path, bytes: usize, creds: Vec<Cred>) -> bool {
        let _io = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if bytes == 0 || bytes > self.max_blob_bytes.min(self.max_per_instance_bytes).min(self.max_total_bytes) { return false; }
        let meta = Meta { bytes, updated_at: now_ms(), seq: next_seq(), creds };
        if self.publish_file(instance, scope, key, tmp, &meta).is_err() { return false; }
        let blob_key = (instance.to_string(), scope.to_string(), key.to_string());
        self.index.lock().unwrap_or_else(|e| e.into_inner()).insert(blob_key.clone(), meta);
        self.maybe_sweep_expired();
        self.enforce_budgets(&blob_key)
    }

    /// 单独写一份 `.meta`（creds-only 更新只动它）。
    fn write_meta(
        &self,
        instance: &str,
        scope: &str,
        key: &str,
        bytes: usize,
        updated_at: u64,
        creds: &[Cred],
    ) -> std::io::Result<()> {
        let dir = self.dir_for(instance);
        std::fs::create_dir_all(&dir)?;
        let record = serde_json::json!({
            "instance": instance,
            "scope": scope,
            "key": key,
            "bytes": bytes,
            "updatedAt": updated_at,
            "creds": creds
                .iter()
                .map(|cred| serde_json::json!({
                    "hash": hex_of(&cred.hash),
                    "expiresAt": cred.expires_at,
                }))
                .collect::<Vec<_>>(),
        });
        let target = self.meta_path(instance, scope, key);
        let tmp = dir.join(format!(
            "{}.meta.{}.tmp",
            Self::hash_for(scope, key),
            next_seq()
        ));
        let payload = serde_json::to_vec(&record).unwrap_or_default();
        if let Err(error) = std::fs::write(&tmp, payload) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        if let Err(error) = std::fs::File::open(&tmp).and_then(|file| file.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        Ok(())
    }

    /// 从 `updated_at` 最旧的开始淘汰，直到落回实例/全局预算之内。
    ///
    /// 刚写进去的那条是这里最新的，正常不会先被淘汰；只有当它自己就超过预算时才会
    /// 把自己删掉并返回 `false`（那种配置下它本就不该被收下）。
    ///
    /// **锁内只摘索引，删盘放到锁外**：删文件是这里最慢的一段，把它留在锁里会让每次
    /// put 都按表大小线性变慢。
    fn enforce_budgets(&self, keep: &BlobKey) -> bool {
        let (victims, kept) = {
            let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let mut victims: Vec<BlobKey> = Vec::new();
            let mut kept = true;

            loop {
                let total: usize = index
                    .iter()
                    .filter(|(key, _)| key.0 == keep.0)
                    .map(|(_, meta)| meta.bytes)
                    .sum();
                if total <= self.max_per_instance_bytes {
                    break;
                }
                let victim = index
                    .iter()
                    .filter(|(key, _)| key.0 == keep.0 && *key != keep)
                    .min_by_key(|(_, meta)| (meta.updated_at, meta.seq))
                    .map(|(key, _)| key.clone());
                match victim {
                    Some(victim) => {
                        index.remove(&victim);
                        victims.push(victim);
                    }
                    None => {
                        index.remove(keep);
                        victims.push(keep.clone());
                        kept = false;
                        break;
                    }
                }
            }

            if kept {
                loop {
                    let total: usize = index.values().map(|meta| meta.bytes).sum();
                    if total <= self.max_total_bytes {
                        break;
                    }
                    let victim = index
                        .iter()
                        .filter(|(key, _)| *key != keep)
                        .min_by_key(|(key, meta)| (key.0 != keep.0, meta.updated_at, meta.seq))
                        .map(|(key, _)| key.clone());
                    match victim {
                        Some(victim) => {
                            index.remove(&victim);
                            victims.push(victim);
                        }
                        None => {
                            index.remove(keep);
                            victims.push(keep.clone());
                            kept = false;
                            break;
                        }
                    }
                }
            }

            (victims, kept)
        };

        if !victims.is_empty() {
            self.evicted
                .fetch_add(victims.len() as u64, Ordering::Relaxed);
            for victim in &victims {
                if victim.0 != keep.0 {
                    crate::tunnel::log(format!("blob global eviction writer={} victim={} scope={}", keep.0, victim.0, victim.1));
                }
                self.remove_files(victim);
            }
        }
        kept
    }

    /// 删掉一条 blob 的两份文件（锁外调用）。
    fn remove_files(&self, key: &BlobKey) {
        let _ = std::fs::remove_file(self.blob_path(&key.0, &key.1, &key.2));
        let _ = std::fs::remove_file(self.meta_path(&key.0, &key.1, &key.2));
    }

    /// 节流后的过期清理：每 `SWEEP_INTERVAL_MS` 最多一次。
    ///
    /// 每次 `get` 都全表扫一遍再逐个删盘，代价随表大小线性涨；而清理晚一分钟没有
    /// 后果（读时另有 TTL 判据，过期条目不会给出去）。抢不到这轮就直连返回，不排队。
    fn maybe_sweep_expired(&self) {
        if self.ttl_ms == 0 {
            return;
        }
        let now = now_ms();
        let last = self.last_sweep_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < SWEEP_INTERVAL_MS {
            return;
        }
        if self
            .last_sweep_ms
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.sweep_expired(now);
    }

    /// 清掉超过 TTL 的条目。`ttl_ms == 0` 视为不设 TTL。
    fn sweep_expired(&self, now: u64) {
        if self.ttl_ms == 0 {
            return;
        }
        let expired: Vec<BlobKey> = {
            let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<BlobKey> = index
                .iter()
                .filter(|(_, meta)| now.saturating_sub(meta.updated_at) >= self.ttl_ms)
                .map(|(key, _)| key.clone())
                .collect();
            for key in &keys {
                index.remove(key);
            }
            keys
        };
        if expired.is_empty() {
            return;
        }
        self.evicted
            .fetch_add(expired.len() as u64, Ordering::Relaxed);
        // 一行汇总：盘上少了这么多条，是 TTL 收的，不是凭据被吊销或写坏了。
        // 逐条记会是一次清理几百行，而它们说的是同一件事。
        crate::tunnel::log(format!(
            "blob ttl sweep: {} 条超过 {}s 未访问，已删除",
            expired.len(),
            self.ttl_ms / 1000
        ));
        for key in &expired {
            self.remove_files(key);
        }
    }

    /// 启动时扫 `root/<instance>/ *.meta` 重建索引（懒加载，读的是小文件）。
    ///
    /// 顺手清两类垃圾：没有 `.meta` 的孤儿 `.blob`（上次写到一半被杀），以及残留的
    /// `.tmp`。有 `.meta` 却没有正文的条目直接丢掉——索引里留着它只会让 `/status`
    /// 的字节数说谎，读也永远读不到。
    fn rebuild_index(&self) {
        let Ok(instance_dirs) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
        for instance_dir in instance_dirs.flatten() {
            let Ok(files) = std::fs::read_dir(instance_dir.path()) else {
                continue;
            };
            let mut metas: Vec<(PathBuf, String)> = Vec::new();
            let mut blobs: Vec<(PathBuf, String)> = Vec::new();
            let mut temps: Vec<PathBuf> = Vec::new();
            for file in files.flatten() {
                let path = file.path();
                match path.extension().and_then(|e| e.to_str()) {
                    Some("meta") => metas.push((path.clone(), stem_of(&path))),
                    Some("blob") => blobs.push((path.clone(), stem_of(&path))),
                    Some("tmp") => temps.push(path),
                    _ => {}
                }
            }
            // 残留临时文件一律清掉：它们是「写了一半」的中间物，没有恢复价值。
            for temp in temps {
                let _ = std::fs::remove_file(temp);
            }
            let mut live: Vec<String> = Vec::new();
            for (path, stem) in &metas {
                match read_meta_record(path) {
                    Some(record) => {
                        let blob_path = instance_dir.path().join(format!("{stem}.blob"));
                        if !blob_path.exists() {
                            // 有 meta 没正文：清掉这份 meta，别让索引记一条读不到的。
                            let _ = std::fs::remove_file(path);
                            continue;
                        }
                        live.push(stem.clone());
                        index.insert(
                            (record.instance, record.scope, record.key),
                            Meta {
                                bytes: record.bytes,
                                updated_at: record.updated_at,
                                seq: next_seq(),
                                creds: record.creds,
                            },
                        );
                    }
                    None => {
                        // 解析不出来（截断 / 手改坏）就丢掉，正文由孤儿清理接手。
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            // 没有 meta 的孤儿 `.blob`：正文在盘上但没人认得它。
            for (path, stem) in blobs {
                if !live.contains(&stem) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// 文件名去掉扩展名的部分（`<hash>.blob` → `<hash>`）。
fn stem_of(path: &std::path::Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

/// 重建索引时读一份 `.meta`。形状不对返回 `None`（整条丢弃）。
struct MetaRecord {
    instance: String,
    scope: String,
    key: String,
    bytes: usize,
    updated_at: u64,
    creds: Vec<Cred>,
}

fn read_meta_record(path: &std::path::Path) -> Option<MetaRecord> {
    let raw = std::fs::read(path).ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&raw).ok()?;
    let instance = value.get("instance")?.as_str()?.to_string();
    let scope = value.get("scope")?.as_str()?.to_string();
    let key = value.get("key")?.as_str()?.to_string();
    let bytes = value.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let updated_at = value
        .get("updatedAt")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(now_ms);
    let creds = value
        .get("creds")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    // 旧条目直接是 hex 串（没有 expiresAt）：按不过期读，只到 blob 的 TTL。
                    if let Some(raw) = item.as_str() {
                        return decode_hex32(raw).map(|hash| Cred {
                            hash,
                            expires_at: 0,
                        });
                    }
                    let hash = decode_hex32(item.get("hash")?.as_str()?)?;
                    let expires_at = item
                        .get("expiresAt")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        .max(0);
                    Some(Cred { hash, expires_at })
                })
                .take(MAX_CREDS)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(MetaRecord {
        instance,
        scope,
        key,
        bytes,
        updated_at,
        creds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-blob-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 不过期的凭据（`expiresAt == 0`，旧条目同口径）。
    fn cred(tag: &[u8]) -> Cred {
        Cred {
            hash: sha256_bytes(tag),
            expires_at: 0,
        }
    }

    #[test]
    fn put_then_get_roundtrips_the_cipher() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        let credential = cred(b"device-a");
        let cipher = b"sealed-envelope-bytes".to_vec();
        assert!(store.put("inst-1", "messages", "sess-1", &cipher, vec![credential]));

        assert_eq!(
            store.get("inst-1", "messages", "sess-1", b"device-a"),
            Some(cipher.clone()),
            "正确凭据要能取回原样密文"
        );
        let (bytes, updated_at) = store
            .fetch("inst-1", "messages", "sess-1", b"device-a")
            .expect("命中要带 updatedAt");
        assert_eq!(bytes, cipher);
        assert!(updated_at > 0);
    }

    #[test]
    fn wrong_credential_is_rejected() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        let credential = cred(b"device-a");
        store.put("inst-1", "file", "file-1", b"payload", vec![credential]);
        assert_eq!(store.get("inst-1", "file", "file-1", b"device-b"), None);
        assert_eq!(store.get("inst-1", "file", "file-1", b""), None);
        assert!(store.get("inst-1", "file", "file-1", b"device-a").is_some());
    }

    #[test]
    fn credential_expiry_uses_the_same_bounded_clock_tolerance_as_mirror() {
        let credential = Cred { hash: [0; 32], expires_at: 1_000_000 };
        assert!(credential.valid_at(1_000_000 + crate::mirror::CREDENTIAL_CLOCK_SKEW_MS - 1));
        assert!(!credential.valid_at(1_000_000 + crate::mirror::CREDENTIAL_CLOCK_SKEW_MS));
        assert!(!credential.valid_at(i64::MAX));
        assert!(Cred { hash: [0; 32], expires_at: 0 }.valid_at(i64::MAX));
    }

    /// 凭据带 `expiresAt`：过期超过容差后拒绝；没有这个字段的旧条目照旧有效。
    #[test]
    fn expired_credential_stops_reading() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        let past = Cred {
            hash: sha256_bytes(b"device-old"),
            expires_at: 1,
        };
        let forever = Cred {
            hash: sha256_bytes(b"device-new"),
            expires_at: 0,
        };
        assert!(store.put(
            "inst-1",
            "messages",
            "sess-1",
            b"payload",
            vec![past, forever]
        ));
        assert_eq!(
            store.get("inst-1", "messages", "sess-1", b"device-old"),
            None,
            "过期的凭据不能再读到密文"
        );
        assert!(
            store
                .get("inst-1", "messages", "sess-1", b"device-new")
                .is_some(),
            "expiresAt=0 的旧条目按不过期处理"
        );
    }

    /// `cipher` 为空串 = 只更新 creds/元数据，密文原样不动。
    #[test]
    fn empty_cipher_only_updates_creds() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        let cipher = b"sealed-envelope-bytes".to_vec();
        assert!(store.put(
            "inst-1",
            "messages",
            "sess-1",
            &cipher,
            vec![cred(b"device-a")]
        ));
        // 新配对了一台：只换 creds。
        assert!(store.put(
            "inst-1",
            "messages",
            "sess-1",
            b"",
            vec![cred(b"device-a"), cred(b"device-b")]
        ));
        assert_eq!(
            store.get("inst-1", "messages", "sess-1", b"device-b"),
            Some(cipher.clone()),
            "creds-only 更新后新设备能读到原来那份密文"
        );
        // 目标不存在时不能凭空造一条没有正文的 blob。
        assert!(!store.put("inst-1", "messages", "missing", b"", vec![cred(b"device-a")]));
    }

    /// scope 只认白名单，creds 必须非空且不超过 `MAX_CREDS` 条。
    ///
    /// 上限与插件 `activeDigests`（200）一致：收窄会让凭据多的实例整条被拒，而
    /// `blobPut` 没有回执，现场只是「离线历史一直存不上」。
    #[test]
    fn invalid_scope_or_creds_are_refused() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        assert!(!store.put("inst-1", "settings", "k", b"payload", vec![cred(b"a")]));
        assert!(!store.put("inst-1", "messages", "k", b"payload", Vec::new()));
        let too_many: Vec<Cred> = (0..201).map(|i| cred(format!("d{i}").as_bytes())).collect();
        assert!(!store.put("inst-1", "messages", "k", b"payload", too_many));
        let ok: Vec<Cred> = (0..200).map(|i| cred(format!("d{i}").as_bytes())).collect();
        assert!(store.put("inst-1", "messages", "k", b"payload", ok), "200 条是上限，要能过");
    }

    #[test]
    fn delete_removes_blob_and_index_entry() {
        let store = BlobStore::new(temp_root(), 1024, 4096, 8192, 3600).unwrap();
        assert!(store.put(
            "inst-1",
            "messages",
            "sess-1",
            b"payload",
            vec![cred(b"device-a")]
        ));
        assert!(store.delete("inst-1", "messages", "sess-1"));
        assert_eq!(store.get("inst-1", "messages", "sess-1", b"device-a"), None);
        assert_eq!(store.stats().0, 0);
        assert!(!store.delete("inst-1", "messages", "sess-1"), "重复删除返回 false");
    }

    #[test]
    fn oversized_single_blob_is_refused() {
        let store = BlobStore::new(temp_root(), 16, 4096, 8192, 3600).unwrap();
        let credential = cred(b"device-a");
        assert!(!store.put("inst-1", "messages", "big", &vec![0u8; 17], vec![credential]));
        assert_eq!(store.get("inst-1", "messages", "big", b"device-a"), None);
    }

    #[test]
    fn over_budget_evicts_the_oldest_blob() {
        // 每实例预算 300B：连推两条 200B，最早那条要被淘汰。
        let store = BlobStore::new(temp_root(), 1024, 300, 8192, 3600).unwrap();
        let credential = cred(b"device-a");
        assert!(store.put("inst-1", "messages", "old", &vec![1u8; 200], vec![credential.clone()]));
        assert!(store.put("inst-1", "messages", "new", &vec![2u8; 200], vec![credential]));

        assert_eq!(
            store.get("inst-1", "messages", "old", b"device-a"),
            None,
            "最旧的那条要被淘汰"
        );
        assert!(
            store.get("inst-1", "messages", "new", b"device-a").is_some(),
            "刚推的那条要留下"
        );
        let (count, total, evicted) = store.stats();
        assert_eq!(count, 1);
        assert!(total <= 300);
        assert_eq!(evicted, 1, "淘汰数要记进 /status 那份账");
    }

    #[test]
    fn global_budget_prefers_the_writing_instances_own_old_blobs() {
        let store = BlobStore::new(temp_root(), 200, 1000, 300, 3600).unwrap();
        assert!(store.put("quiet", "messages", "old", &[1; 100], vec![cred(b"device")]));
        assert!(store.put("busy", "messages", "a", &[2; 100], vec![cred(b"device")]));
        assert!(store.put("busy", "messages", "b", &[3; 150], vec![cred(b"device")]));
        assert!(store.get("quiet", "messages", "old", b"device").is_some());
        assert!(store.get("busy", "messages", "a", b"device").is_none());
        assert_eq!(store.get("busy", "messages", "b", b"device").unwrap(), vec![3; 150]);
    }

    #[test]
    fn rejected_replacement_keeps_existing_blob_and_creds() {
        let store = BlobStore::new(temp_root(), 200, 20, 300, 3600).unwrap();
        assert!(store.put("i", "messages", "k", b"old", vec![cred(b"old-device")]));
        assert!(!store.put("i", "messages", "k", &[4; 21], vec![cred(b"new-device")]));
        assert_eq!(store.get("i", "messages", "k", b"old-device").unwrap(), b"old");
        assert!(store.get("i", "messages", "k", b"new-device").is_none());
    }

    /// TTL 过期在**读**时判定（不依赖清理跑过），盘上垃圾由清理收掉。
    #[test]
    fn expired_blobs_are_refused_on_read_and_swept() {
        // ttl_ms 走内部构造；推完睡过 5ms，读时按 TTL 判掉。
        let store = BlobStore::build(temp_root(), 1024, 4096, 8192, 1).unwrap();
        let credential = cred(b"device-a");
        assert!(store.put("inst-1", "messages", "ttl", b"payload", vec![credential]));
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(store.get("inst-1", "messages", "ttl", b"device-a"), None);
        // 清理是节流的，所以直接触发一次看盘上那条有没有被收掉。
        store.sweep_expired(now_ms());
        assert_eq!(store.stats().0, 0, "过期条目要被清掉");
    }

    /// 把一条条目的落地时刻拨回去（不靠 sleep，免得机器忙的时候抖成假失败）。
    fn age_blob(store: &BlobStore, ago_ms: u64) {
        let mut index = store.index.lock().unwrap();
        index
            .get_mut(&("inst-1".to_string(), "messages".to_string(), "sess-1".to_string()))
            .expect("条目要在")
            .updated_at = now_ms().saturating_sub(ago_ms);
    }

    fn meta_updated_at(store: &BlobStore) -> u64 {
        let raw = std::fs::read(store.meta_path("inst-1", "messages", "sess-1")).expect("meta 要在");
        let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        value.get("updatedAt").and_then(|v| v.as_u64()).expect("meta 要带 updatedAt")
    }

    /// TTL 按**最近访问**算：读一次就把空闲计时拨回去，内存与盘上的 meta 一起走。
    ///
    /// 宿主按内容指纹增量推，静置会话的指纹不变就不会重推；只按落地时刻算 TTL 时，
    /// 一台连续运行超过 TTL 的宿主会把这段时间没人动过的会话离线历史整段丢掉。
    #[test]
    fn a_successful_read_extends_the_ttl_clock() {
        let store = BlobStore::build(temp_root(), 1024, 4096, 8192, 3_600_000).unwrap();
        assert!(store.put("inst-1", "messages", "sess-1", b"payload", vec![cred(b"device-a")]));
        age_blob(&store, 3_000_000);
        assert_eq!(
            store.get("inst-1", "messages", "sess-1", b"device-a").unwrap(),
            b"payload",
            "还在 TTL 里，读得到"
        );
        let refreshed = store
            .index
            .lock()
            .unwrap()
            .get(&("inst-1".to_string(), "messages".to_string(), "sess-1".to_string()))
            .unwrap()
            .updated_at;
        assert!(now_ms().saturating_sub(refreshed) < 1_000, "命中要把计时推到现在");
        assert!(
            now_ms().saturating_sub(meta_updated_at(&store)) < 1_000,
            "续期要落盘，否则重启后又按旧时刻判过期"
        );
    }

    /// creds-only 那一轮也算宿主重推：重配手机同样要把 TTL 推到现在。
    #[test]
    fn a_creds_only_push_extends_the_ttl_clock() {
        let store = BlobStore::build(temp_root(), 1024, 4096, 8192, 3_600_000).unwrap();
        assert!(store.put("inst-1", "messages", "sess-1", b"payload", vec![cred(b"device-a")]));
        age_blob(&store, 3_000_000);
        assert!(store.put(
            "inst-1",
            "messages",
            "sess-1",
            b"",
            vec![cred(b"device-a"), cred(b"device-b")]
        ));
        assert!(
            now_ms().saturating_sub(meta_updated_at(&store)) < 1_000,
            "重推过 creds 的条目要按这一刻续期"
        );
    }

    /// 读不到时要说清是哪一种：过期、凭据不对、没有这条。http 层按它分开记账。
    #[test]
    fn misses_report_why() {
        let store = BlobStore::build(temp_root(), 1024, 4096, 8192, 3_600_000).unwrap();
        assert!(store.put("inst-1", "messages", "sess-1", b"payload", vec![cred(b"device")]));
        assert_eq!(
            store.fetch_with_any("inst-1", "messages", "missing", &["device".into()]),
            Err(Miss::Absent)
        );
        assert_eq!(
            store.fetch_with_any("inst-1", "messages", "sess-1", &[]),
            Err(Miss::Unauthorized),
            "没带凭据不算没这条"
        );
        assert_eq!(
            store.fetch_with_any("inst-1", "messages", "sess-1", &["other".into()]),
            Err(Miss::Unauthorized)
        );
        age_blob(&store, 3_600_000);
        assert_eq!(
            store.fetch_with_any("inst-1", "messages", "sess-1", &["device".into()]),
            Err(Miss::Expired)
        );
    }

    /// 启动重建：孤儿 `.blob`（没有 meta）与残留 `.tmp` 一律清掉，能读的照旧重建。
    #[test]
    fn rebuild_drops_orphans_and_temps() {
        let root = temp_root();
        let credential = cred(b"device-a");
        {
            let store = BlobStore::new(root.clone(), 1024, 4096, 8192, 3600).unwrap();
            assert!(store.put(
                "inst-1",
                "messages",
                "sess-1",
                b"payload",
                vec![credential]
            ));
        }
        // 造两样垃圾：一份没有 meta 的正文、一份写了一半的临时文件。
        let dir = root.join(hex_of(&sha256_bytes(b"inst-1")));
        std::fs::write(dir.join("deadbeef.blob"), b"orphan").unwrap();
        std::fs::write(dir.join("cafebabe.blob.1.tmp"), b"half").unwrap();

        let store = BlobStore::new(root.clone(), 1024, 4096, 8192, 3600).unwrap();
        assert!(
            store.get("inst-1", "messages", "sess-1", b"device-a").is_some(),
            "有 meta 有正文的条目要能重建出来"
        );
        assert!(!dir.join("deadbeef.blob").exists(), "孤儿正文要清掉");
        assert!(!dir.join("cafebabe.blob.1.tmp").exists(), "残留临时文件要清掉");
    }
}
