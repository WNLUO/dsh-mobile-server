// 2026-12-13：公用中转按设备令牌桶限流（读写同桶）与重连接续，开关默认关。
// 控制帧走独立有界队列并优先投递；帧滞留或长时间无有效投递按 stale 关链。
// 隧道心跳 PING/PONG 与控制帧同口径放行积压门槛，普通数据预算保持不变。
//! 管理单条隧道、转发名额与双向排队字节预算。
//!
//! 自建版没有实例注册、没有多租户：同一时刻只服务**一条**宿主隧道。新连接直接取代旧的
//! ——旧连接上还挂着的请求会被一次性失败掉，否则那些帧会继续被处理进一个已经没人要的
//! 隧道对象（旧连接可能还停在 OPEN，收不到 close 帧）。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dsh_relay_protocol::{encode_frame, t, Payload};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;

/// 一条隧道发往宿主方向的帧。发送经过一个专用的写任务串行化，
/// 这样「选帧 → 写 socket」不会和别的写操作交错。
/// 控制帧与数据帧分走两条有界通道，写任务优先取控制帧；入队时刻记在隧道自己的
/// 队列账上（mpsc 是 FIFO，队首就是最早一帧），用于滞留判定。
pub type OutFrame = Message;

/// 隧道上等待中的条目：一次 HTTP 往返，或一条手机 WS 的桥接。
#[derive(Debug)]
pub enum Pending {
    /// 一次 HTTP 请求的响应通道。宿主回 httpHead 时把响应头发过来，之后用 chunk 流式推进。
    Http(HttpPending),
    /// 一条手机 WebSocket 的桥接。
    Ws(WsPending),
    /// 已经结束、只剩回收（避免在遍历时移除）。
    Done,
}

#[derive(Debug)]
pub struct HttpPending {
    pub sse: bool,
    /// 这条流是哪台设备开的（`X-Dsh-Device`，缺了就退回设备凭据原文）。
    ///
    /// 只用来数「同一台设备占了几条」和顶掉它自己的旧流，不参与任何鉴权：中转照旧把
    /// 请求原样转给宿主，认不认由宿主决定。没有这个头的老客户端一律算作「同一个未知设备」，
    /// 于是它们之间也会互相顶——这比让一台失控设备吃光全场名额要好。
    pub device: Option<String>,
    /// 宿主已经发过 httpHead 之后，响应数据从这里流回手机。
    pub head_tx: Option<oneshot::Sender<HttpHead>>,
    /// 头超时的截止时间（没有收到 httpHead 之前有效）。
    pub header_deadline: Option<Instant>,
    /// SSE 空闲哨兵的截止时间（收到 httpHead 之后有效）。
    pub idle_deadline: Option<Instant>,
    /// 收到 httpHead 之后，响应数据从这里推给写回手机的任务。
    pub chunk_tx: Option<mpsc::Sender<crate::proxy::ResponseChunk>>,
    /// 包含正在写 socket 的那一块，写完才归还预算。
    pub queued_bytes: Arc<AtomicUsize>,
    pub paused_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct HttpHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct WsPending {
    /// 发往手机 WS 的通道。手机那条连接由它自己的任务读。
    pub phone_tx: Option<mpsc::Sender<Message>>,
    /// 宿主已经确认 wsOpen（可能尚未排空成功，排空失败后仍允许再试）。
    pub opened: bool,
    /// 宿主已经确认 wsOpen 且预排队帧已排空。
    pub ready: bool,
    /// 未就绪时暂存的上行帧与字节数；失败帧放回队首，后续帧原序保留。
    pub queued: VecDeque<Message>,
    pub queued_bytes: usize,
    /// 下行队列与正在写出的数据共用一个字节预算。
    pub phone_bytes: Arc<AtomicUsize>,
    /// 手机 WS 的最近活跃时间（半开判定用）。
    pub last_active: Instant,
}

impl WsPending {
    /// 未收到 wsOpen 的上行数据只暂存；调用者持有 pending 锁以保序。
    pub fn queue_upstream(&mut self, message: Message, limit: usize) -> bool {
        let bytes = message.len();
        if self.queued.len() >= 256 || bytes > limit.saturating_sub(self.queued_bytes) {
            return false;
        }
        self.queued_bytes += bytes;
        self.queued.push_back(message);
        true
    }

    pub fn send_phone(&self, message: Message, limit: usize) -> bool {
        let Some(sender) = self.phone_tx.as_ref() else { return false };
        let bytes = ws_data_bytes(&message);
        if bytes > limit.saturating_sub(self.phone_bytes.load(Ordering::SeqCst)) {
            return false;
        }
        self.phone_bytes.fetch_add(bytes, Ordering::SeqCst);
        if sender.try_send(message).is_err() {
            self.phone_bytes.fetch_sub(bytes, Ordering::SeqCst);
            return false;
        }
        true
    }
}

/// ping / pong / close 不占数据预算，仍受通道槽位限制。
pub(crate) fn ws_data_bytes(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) => bytes.len(),
        _ => 0,
    }
}

/// 一条隧道的运行时状态。
pub struct Tunnel {
    /// 发往宿主的数据帧队列。有界 mpsc，超限只丢这一帧，照旧不关隧道。
    pub data_tx: mpsc::Sender<OutFrame>,
    /// 发往宿主的控制帧队列。默认与数据通道同源，生产连接在 ws.rs 里换成独立通道。
    control_tx: std::sync::Mutex<mpsc::Sender<OutFrame>>,
    /// 是否已换上独立控制通道。没有时维持单通道契约：满了只丢这一帧。
    control_separate: AtomicBool,
    pub pending: std::sync::Mutex<HashMap<u64, Pending>>,
    pub next_id: AtomicU64,
    /// 隧道发往宿主方向的积压字节数。
    ///
    /// tokio-tungstenite 没有 `ws.bufferedAmount`，所以这里自己记账：每发一帧加，
    /// 写任务真正把字节写出去之后减。判定水位读这个值。
    pub backlog: std::sync::Arc<AtomicI64>,
    pub connected_at: Instant,
    pub last_seen: std::sync::Mutex<Instant>,
    /// 这条隧道在 `register` 帧里自报的 instanceId。空串 = 还没自报家门。
    ///
    /// 只给「按实例记账」的地方用（迁移台账就是一处）：记录键必须是这条隧道自己的
    /// 身份，不能是调用方手里那个字符串——否则一条隧道就能替别家登记。
    instance_id: std::sync::Mutex<String>,
    /// 隧道被取代或断开时置位，后续帧一律丢弃。
    pub closed: std::sync::atomic::AtomicBool,
    /// 与 `backlog` 同一个计数的另一个句柄。
    backlog_arc: std::sync::Arc<AtomicI64>,
    /// 队列记账：在队帧数、其中数据帧数、最早一帧的入队时刻。
    queue_book: std::sync::Mutex<QueueBook>,
    /// 最近一次真正把**数据帧**写进 socket 的时刻。ping/pong 不算：它们只证明
    /// socket 活着，证明不了对端还在读。
    last_data_delivery: std::sync::Mutex<Instant>,
    /// 写任务正卡在 socket.send 上（帧已出队但还没真正投递）。
    delivery_busy: AtomicBool,
    /// 关链时打断读循环的通知。只置 `closed` 不够：读循环阻塞在 source.next() 上，
    /// 没人看标志位，日志说终止了连接却还挂着。
    kill_tx: std::sync::Mutex<Option<oneshot::Sender<String>>>,
    /// 公用中转的按设备令牌桶。开关关时永远是 None，一行判定都不做。
    rate_bucket: std::sync::Mutex<Option<TokenBucket>>,
}

#[derive(Default)]
struct QueueBook {
    data_count: usize,
    control_count: usize,
    data_oldest: Option<Instant>,
    control_oldest: Option<Instant>,
}

/// 帧在队列里待久了就是 stale：socket 活着不等于对端在读。
pub fn frame_is_stale(enqueued_at: Instant, now: Instant, sojourn: Duration) -> bool {
    now.saturating_duration_since(enqueued_at) > sojourn
}

/// 投递探针：有数据还挂着、却长时间没有一次真正的写入，才算「无有效投递」。
/// ping/pong 只刷新 socket 存活，不刷新这个期限。
pub fn delivery_probe_stalled(
    now: Instant,
    last_data_delivery: Instant,
    data_pending: usize,
    writing: bool,
    sojourn: Duration,
) -> bool {
    (data_pending > 0 || writing)
        && now.saturating_duration_since(last_data_delivery) > sojourn
}

/// 心跳拍：Delay 模式。积压的 tick 不补发，避免重连 / 背压恢复后一拍接一拍立刻判死。
pub fn heartbeat_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// 读端因背压暂停时跳过 pong 看门狗：那是「还没轮到读」，不是死链。
/// 两个时刻都是**单调经过毫秒**（由调用方按自己的零点算），不是墙钟：钟被 NTP 校一下
/// 就会把在线隧道一起判死，或者让判死窗口整段失灵。
pub fn pong_watchdog_should_kill(
    now_ms: i64,
    last_pong_ms: i64,
    timeout_ms: i64,
    backpressured: bool,
) -> bool {
    !backpressured && now_ms.saturating_sub(last_pong_ms) > timeout_ms
}

/// 按设备令牌桶：容量 = 1 秒速率，按字节扣减，单调时钟线性补充。
///
/// 只做纯判定，不碰时钟以外的状态；读写两侧共用同一个桶（挂在隧道上，一条隧道只属于
/// 一台设备），所以一台设备上下行加起来也只拿到配置的那一份带宽。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBucket {
    tokens: u64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: u64, now: Instant) -> Self {
        Self { tokens: capacity, last: now }
    }

    /// 取走 `bytes` 个令牌；不够就一个也不扣并返回 false（调用方按现有背压口径拒这一帧）。
    pub fn try_take(&mut self, bytes: usize, rate: u64, capacity: u64, now: Instant) -> bool {
        if now > self.last {
            let elapsed_ns = now.duration_since(self.last).as_nanos();
            let refill = (elapsed_ns.saturating_mul(rate as u128) / 1_000_000_000)
                .min(u64::MAX as u128) as u64;
            self.tokens = self.tokens.saturating_add(refill).min(capacity);
            self.last = now;
        }
        let bytes = bytes as u64;
        if bytes <= self.tokens {
            self.tokens -= bytes;
            true
        } else {
            false
        }
    }
}

/// 隧道发往宿主方向的积压上限（与 Node 版同名常量）。
pub const MAX_TUNNEL_BUFFERED_BYTES: i64 = 16 * 1024 * 1024;
/// 停读手机上行的高水位。
pub const TUNNEL_FEED_HIGH_WATER_BYTES: i64 = MAX_TUNNEL_BUFFERED_BYTES / 2;
/// 回落到这个水位就恢复读。
pub const TUNNEL_FEED_LOW_WATER_BYTES: i64 = MAX_TUNNEL_BUFFERED_BYTES / 4;
/// 控制帧通道容量。写任务停摆时控制帧也会堆满：满了关链，不静默丢取消与心跳。
pub const CONTROL_QUEUE_CAPACITY: usize = 256;
/// 帧滞留 / 无有效投递的期限。超过就按 stale 关链（与响应背压 30s 同档）。
pub const TUNNEL_SOJOURN_MS: i64 = 30_000;

/// 不受积压门槛管的小控制帧：取消 / 暂停 / 恢复 / 关闭 / 心跳。
///
/// 积压恰恰是最需要它们的时候。一帧取消送不出去，宿主会继续往一条已经堵死的管道里灌；
/// 一帧关闭送不出去，宿主本机那条上游连接永远等不到收尾。心跳一样是几字节：中转 PING
/// 发不出去、PONG 回不来，两端会把还在传数据的隧道同时判死。放行不会让积压变坏。
/// 带数据的帧照旧被挡——那正是背压本身。
fn is_control_frame(frame_type: u8) -> bool {
    matches!(
        frame_type,
        t::HTTP_CANCEL | t::HTTP_PAUSE | t::HTTP_RESUME | t::WS_CLOSE | t::PING | t::PONG
    )
}

impl Tunnel {
    pub fn new(data_tx: mpsc::Sender<OutFrame>) -> Arc<Self> {
        // 默认与数据通道同源，保持 Tunnel::new 的单通道契约（proxy / blob 侧照旧）。
        // 真正的中转连接用 install_control_channel 换成独立通道，写任务才优先取控制帧。
        let control_tx = data_tx.clone();
        let backlog_arc = std::sync::Arc::new(AtomicI64::new(0));
        Arc::new(Self {
            data_tx,
            control_tx: std::sync::Mutex::new(control_tx),
            control_separate: AtomicBool::new(false),
            pending: std::sync::Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            backlog: backlog_arc.clone(),
            backlog_arc,
            connected_at: Instant::now(),
            last_seen: std::sync::Mutex::new(Instant::now()),
            instance_id: std::sync::Mutex::new(String::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
            queue_book: std::sync::Mutex::new(QueueBook::default()),
            last_data_delivery: std::sync::Mutex::new(Instant::now()),
            delivery_busy: AtomicBool::new(false),
            kill_tx: std::sync::Mutex::new(None),
            rate_bucket: std::sync::Mutex::new(None),
        })
    }

    /// 记下这条隧道在 `register` 帧里自报的 instanceId。
    ///
    /// 一条隧道只认第一个身份：之后只允许同值重报（宿主断了重发注册就是这样）。
    /// 返回 `false` 表示这条连接已经绑了别的实例——一条隧道只能是「一台宿主」，
    /// 否则它自报一批 instanceId 就能把那些实例的手机请求全揽过来。空 id 不算拒绝。
    pub fn bind_instance(&self, instance_id: &str) -> bool {
        let key = instance_id.trim();
        if key.is_empty() {
            return true;
        }
        let mut current = self.instance_id.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_empty() {
            *current = key.to_string();
            true
        } else {
            current.as_str() == key
        }
    }

    /// 这条隧道自己登的 instanceId。还没自报家门时是 `None`。
    pub fn instance_id(&self) -> Option<String> {
        let current = self.instance_id.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_empty() {
            None
        } else {
            Some(current.clone())
        }
    }

    /// 公用中转按设备限流：扣掉这一帧的字节数，不够就一个也不扣、返回 false。
    ///
    /// 开关关时恒为 true，现网自建中转一行判定都不做。一条隧道只绑一个实例，桶挂在
    /// 隧道上就等于按实例 id 分桶；读写两侧都调它，合起来只占配置的那一份带宽。
    pub fn take_device_bytes(&self, bytes: usize) -> bool {
        self.take_device_bytes_with(bytes, &crate::config())
    }

    /// 同上，配置显式传入，给守卫用。
    pub(crate) fn take_device_bytes_with(&self, bytes: usize, config: &Config) -> bool {
        if bytes == 0 {
            return true;
        }
        if !config.public_relay_limits {
            return true;
        }
        let rate = config.public_relay_bytes_per_sec as u64;
        let capacity = rate.max(1);
        let now = Instant::now();
        let mut guard = self.rate_bucket.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = guard.get_or_insert_with(|| TokenBucket::new(capacity, now));
        bucket.try_take(bytes, rate, capacity, now)
    }

    /// 同一设备重连时接住旧连接的令牌余量，避免断一下就刷满一个新桶。
    pub fn adopt_rate_bucket(&self, old: &Tunnel) {
        let carried = *old.rate_bucket.lock().unwrap_or_else(|e| e.into_inner());
        if carried.is_some() {
            *self.rate_bucket.lock().unwrap_or_else(|e| e.into_inner()) = carried;
        }
    }

    /// 这条隧道上的下一个帧 id。
    pub fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn backlog(&self) -> i64 {
        self.backlog.load(Ordering::SeqCst)
    }

    /// 积压计数器的句柄，给写任务用（写完减回去）。
    pub fn backlog_handle(&self) -> std::sync::Arc<AtomicI64> {
        self.backlog_arc.clone()
    }

    /// 生产连接换上自己的控制通道；写任务持有 receiver。
    pub fn install_control_channel(&self, tx: mpsc::Sender<OutFrame>) {
        *self.control_tx.lock().unwrap_or_else(|e| e.into_inner()) = tx;
        self.control_separate.store(true, Ordering::SeqCst);
    }

    /// 入队：和记账同锁，写任务不会在记账之前把帧取走。
    fn enqueue(&self, message: Message, control: bool) -> Result<(), mpsc::error::TrySendError<Message>> {
        let mut book = self.queue_book.lock().unwrap_or_else(|e| e.into_inner());
        let result = if control {
            self.control_tx.lock().unwrap_or_else(|e| e.into_inner()).try_send(message)
        } else {
            self.data_tx.try_send(message)
        };
        if result.is_ok() {
            let at = Instant::now();
            if control {
                if book.control_count == 0 {
                    book.control_oldest = Some(at);
                }
                book.control_count += 1;
            } else {
                if book.data_count == 0 {
                    book.data_oldest = Some(at);
                }
                book.data_count += 1;
            }
        }
        result
    }

    /// 帧被写任务取出：此时它已不在队列里，滞留计时到此为止。
    pub fn note_dequeued(&self, control: bool) {
        let mut book = self.queue_book.lock().unwrap_or_else(|e| e.into_inner());
        if control {
            book.control_count = book.control_count.saturating_sub(1);
            if book.control_count == 0 {
                book.control_oldest = None;
            }
        } else {
            book.data_count = book.data_count.saturating_sub(1);
            if book.data_count == 0 {
                book.data_oldest = None;
            }
        }
    }

    /// 写任务开始 / 结束一次 socket 写入。
    pub fn set_delivery_busy(&self, busy: bool) {
        self.delivery_busy.store(busy, Ordering::SeqCst);
    }

    /// 只有数据帧真正写出去才算有效投递；ping/pong 不刷新它。
    pub fn note_data_delivery(&self) {
        *self.last_data_delivery.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub fn delivery_snapshot(&self) -> (Option<Instant>, usize, bool, Instant) {
        let book = self.queue_book.lock().unwrap_or_else(|e| e.into_inner());
        let oldest = match (book.data_oldest, book.control_oldest) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let last = *self.last_data_delivery.lock().unwrap_or_else(|e| e.into_inner());
        (
            oldest,
            book.data_count,
            self.delivery_busy.load(Ordering::SeqCst),
            last,
        )
    }

    pub fn touch(&self) {
        if let Ok(mut last) = self.last_seen.lock() {
            *last = Instant::now();
        }
    }

    pub fn last_seen(&self) -> Instant {
        *self.last_seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// 读循环在 `ws.rs` 里装一个 oneshot，让关链能真正打断阻塞中的 `source.next()`。
    pub fn install_kill_switch(&self, tx: oneshot::Sender<String>) {
        *self.kill_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    /// 关链并带上原因。重复调用只记第一次：控制通道满、滞留超时、心跳超时可能同时发生。
    pub fn kill(&self, reason: &str) {
        if self.is_closed() {
            return;
        }
        self.mark_closed();
        log(format!("tunnel closing: {reason}"));
        if let Some(tx) = self.kill_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(reason.to_string());
        }
    }

    /// 有没有名额再挂一条请求。SSE 单独计数：一次对话占一条，多余的重连应当快速失败。
    pub fn has_capacity(&self, config: &Config, sse: bool) -> bool {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.len() >= config.max_pending {
            return false;
        }
        if !sse {
            return true;
        }
        let sse_count = pending
            .values()
            .filter(|entry| matches!(entry, Pending::Http(http) if http.sse))
            .count();
        sse_count < config.max_sse_connections
    }

    /// HTTP 的容量检查与插入同锁，已终局但写端未退出的条目仍占名额。
    pub fn reserve_http(&self, config: &Config, id: u64, entry: HttpPending) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let sse = pending.values().filter(|item| matches!(item, Pending::Http(http) if http.sse)).count();
        if self.is_closed() || pending.len() >= config.max_pending || (entry.sse && sse >= config.max_sse_connections) {
            return false;
        }
        pending.insert(id, Pending::Http(entry));
        true
    }

    /// 在途请求数与其中的 SSE 条数。
    ///
    /// 容量拒绝必须把这两个数写进日志：只回一句 429，事后完全看不出是哪个闸满了、被谁
    /// 占着（真机现场就是「一片 429，唯一的线索是响应长度 29」）。
    pub fn capacity_snapshot(&self) -> (usize, usize) {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let sse = pending
            .values()
            .filter(|entry| matches!(entry, Pending::Http(http) if http.sse))
            .count();
        (pending.len(), sse)
    }

    /// 这台设备仍在接收上游数据的 SSE 条数；收尾条目仍计入总容量。
    pub fn sse_count_of_device(&self, device: &str) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| matches!(entry, Pending::Http(http) if http.sse && http.chunk_tx.is_some() && http.device.as_deref() == Some(device)))
            .count()
    }

    /// 终止这台设备最早的活动 SSE，写端排空前仍保留容量占位。
    ///
    /// 「新流顶旧流」的取舍：一台设备上同时开两条 SSE 本来就不正常（正常是会话流 +
    /// 设备级流各一条），它到底是「旧的那条已经死了但没人知道」还是「两个页面在看不同的
    /// 会话」，中转分辨不出来。选顶掉旧的，是因为留下来的那条能立刻拿到最新数据，
    /// 而被顶掉的那条客户端会带 lastSeq 重连——代价是一次重放，比让全场 429 便宜。
    ///
    /// 返回 `(id, 响应出口, 头出口)`：两个出口最多有一个是 Some。响应已经开始写的走
    /// chunk 通道收尾；还没等到 httpHead 的，drop 掉 head_tx 就能让那条请求就地失败。
    #[allow(clippy::type_complexity)]
    pub fn take_oldest_sse_of_device(
        &self,
        device: &str,
    ) -> Option<(
        u64,
        Option<mpsc::Sender<crate::proxy::ResponseChunk>>,
        Option<oneshot::Sender<HttpHead>>,
    )> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let victim = pending
            .iter()
            .filter(|(_, entry)| matches!(entry, Pending::Http(http) if http.sse && http.chunk_tx.is_some() && http.device.as_deref() == Some(device)))
            .map(|(id, _)| *id)
            .min()?;
        match pending.get_mut(&victim) {
            Some(Pending::Http(http)) => {
                http.paused_at = None;
                http.idle_deadline = None;
                Some((victim, http.chunk_tx.take(), http.head_tx.take()))
            }
            _ => None,
        }
    }

    /// 手机 WS 的名额检查与占位在同一把锁里完成，握手期间也占名额。
    pub fn reserve_ws(&self, config: &Config, id: u64, entry: WsPending) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let ws_count = pending.values().filter(|entry| matches!(entry, Pending::Ws(_))).count();
        if self.is_closed() || pending.len() >= config.max_pending || ws_count >= config.max_ws_connections {
            return false;
        }
        pending.insert(id, Pending::Ws(entry));
        true
    }

    /// 当前挂着的手机 WS 条数。
    pub fn ws_count(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| matches!(entry, Pending::Ws(_)))
            .count()
    }

    /// 编码并发送一帧给宿主。
    ///
    /// 返回 false 表示**这一帧**没发出去（积压超限或隧道已断），只让本次请求失败，
    /// 不断开整条隧道：一个慢手机不该打断同一条隧道上其它设备与请求。
    pub fn send_frame(&self, frame_type: u8, id: u64, payload: Payload) -> bool {
        self.send_frame_with_config(frame_type, id, payload, &crate::config())
    }

    /// 与 `send_frame` 同逻辑，配置显式传入，给守卫用（不改进程级 OnceLock）。
    fn send_frame_with_config(&self, frame_type: u8, id: u64, payload: Payload, config: &Config) -> bool {
        if self.is_closed() {
            return false;
        }
        let control = is_control_frame(frame_type);
        if !control && self.backlog() > MAX_TUNNEL_BUFFERED_BYTES {
            return false;
        }
        let frame = encode_frame(frame_type, id as u32, &payload);
        let len = frame.len() as i64;
        // 公用中转：数据帧按设备扣令牌，超额跟背压一样只拒这一帧、不关隧道；
        // 控制帧与心跳不占额度，拥塞时仍照旧放行。
        if !control && !self.take_device_bytes_with(frame.len(), config) {
            return false;
        }
        if !control && self.backlog() + len > MAX_TUNNEL_BUFFERED_BYTES {
            return false;
        }
        // 记账在真正入队之前：入队之后写任务随时可能发出并减回去。
        self.backlog.fetch_add(len, Ordering::SeqCst);
        match self.enqueue(Message::Binary(frame.into()), control) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) if control && self.control_separate.load(Ordering::SeqCst) => {
                // 控制通道满说明写任务已经停摆。静默丢取消 / 心跳会让两端互相判死，
                // 所以这里关链，由读循环的 kill 通知收尾。
                self.backlog.fetch_sub(len, Ordering::SeqCst);
                self.kill("control queue full");
                false
            }
            Err(_) => {
                self.backlog.fetch_sub(len, Ordering::SeqCst);
                false
            }
        }
    }

    /// 发一帧 JSON 控制帧。注意 `id as u32` 的截断：与 Node 版 `id >>> 0` 同语义。
    pub fn send_json(&self, frame_type: u8, id: u64, json: &str) -> bool {
        self.send_frame(frame_type, id, Payload::Json(json.to_string()))
    }

    /// 发一帧空载荷。
    pub fn send_empty(&self, frame_type: u8, id: u64) -> bool {
        self.send_frame(frame_type, id, Payload::Empty)
    }
}

/// 隧道注册表：**按实例 id 存多条隧道**。
///
/// 公用中转要同时服务很多台宿主，所以这里不是「一个槽位、后来者顶掉前者」，而是一张
/// `instanceId → 隧道` 的表。同一实例再次连上仍然顶掉它自己那条（那是重连，不是抢别人）。
///
/// 实例 id 还没确定时（宿主刚连上、`register` 帧还没到）先挂在空白键下：那段时间
/// 它不接收任何按实例分发的请求，只等注册。
#[derive(Default)]
pub struct TunnelSlot {
    inner: std::sync::Mutex<HashMap<String, Arc<Tunnel>>>,
}

impl TunnelSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 第一条隧道（给 `/status` 这种「这台中转活着吗」的状态查询用）。
    ///
    /// 公用场景下「有没有隧道」是个已经过时的问法；保留它是为了不破坏既有语义，
    /// 真实的按实例查询走 `get_for`。
    pub fn get(&self) -> Option<Arc<Tunnel>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .next()
            .cloned()
    }

    /// 按实例 id 找隧道。找不到就是 `None`——调用方要回 503，不能退回到「随便挑一条」。
    pub fn get_for(&self, instance_id: &str) -> Option<Arc<Tunnel>> {
        let key = instance_id.trim();
        if key.is_empty() {
            return None;
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    /// 没带实例 id 时的唯一允许退路：**当前只连了一台**才交出去。
    ///
    /// 手动输配对码不是扫码，手机手上没有实例 id 可带。这种请求只有在中转上确实
    /// 只有一台宿主时才无歧义；多台时随便挑一台就是把 A 家的请求送进 B 家的电脑。
    /// 判定和取隧道必须在同一把锁里做，否则「查的时候一台、取的时候变两台」仍会串台。
    pub fn sole(&self) -> Option<Arc<Tunnel>> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut live = map.values().filter(|t| !t.is_closed());
        let first = live.next()?;
        if live.next().is_some() {
            return None;
        }
        Some(first.clone())
    }

    /// 当前在线多少台。面板与日志用它。
    pub fn online_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|t| !t.is_closed())
            .count()
    }

    /// 把一条隧道挂到某个实例上（`register` 帧到达时调用）。
    ///
    /// 同一实例原来那条会被顶掉——那是同一台机器的重连。返回被顶掉的那条，
    /// 调用方负责把它标记关闭并让在途请求快速失败。
    pub fn register(&self, instance_id: &str, tunnel: Arc<Tunnel>) -> Option<Arc<Tunnel>> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let previous = map.insert(instance_id.trim().to_string(), tunnel.clone());
        if let Some(old) = previous.as_ref() {
            if !Arc::ptr_eq(old, &tunnel) {
                tunnel.adopt_rate_bucket(old);
            }
        }
        // 返回值只表示「原来那条」，**跟自己指针相同就当作没有**：宿主断了会重新发
        // register，那是同一条连接重报家门，不该把自己标记关闭。
        match previous {
            Some(old) if Arc::ptr_eq(&old, &tunnel) => None,
            other => other,
        }
    }

    /// 公用中转连接治理版 `register`：同一设备只留一条活隧道。
    ///
    /// 表本身按实例 id 去重，新连接顶掉旧连接。被顶掉的那条**必须当场 kill**——只置
    /// closed 叫不醒阻塞在 `source.next()` 里的读循环，任务与 fd 会留到进程重启。这件事
    /// 不分部署形态，所以 `ws.rs` 拿到返回值后一律自己做；这里在开关打开时再 kill 一次，
    /// 是让「同一设备只留一条」这条治理在该层自己成立（kill 幂等，重复调用只记第一次）。
    /// 开关关着时这里一行都不多做，现网语义不变。
    pub fn register_with_config(
        &self,
        instance_id: &str,
        tunnel: Arc<Tunnel>,
        config: &Config,
    ) -> Option<Arc<Tunnel>> {
        let previous = self.register(instance_id, tunnel);
        if config.public_relay_limits && config.public_relay_max_tunnels_per_device <= 1 {
            if let Some(old) = previous.as_ref() {
                old.kill("replaced by another tunnel of the same device");
            }
        }
        previous
    }

    /// 这台设备当前有几条活隧道（公用中转连接治理的核对口径，0 或 1）。
    pub fn live_count_for(&self, instance_id: &str) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance_id.trim())
            .filter(|tunnel| !tunnel.is_closed())
            .map(|_| 1)
            .unwrap_or(0)
    }

    /// 只有当 `tunnel` 仍是这个实例绑着的那条时才移除。
    ///
    /// 被顶掉的旧连接晚一步走到清理分支时，不能把新连上的那条从表里删掉。按隧道指针删掉
    /// 它绑过的**所有**键：一条隧道只绑一个实例（同连接改绑已被拒），但清理必须删干净，
    /// 不能只删第一个——否则它曾登记过的键会一直指向一条死隧道。
    pub fn clear_if_current(&self, tunnel: &Arc<Tunnel>) -> bool {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = map.len();
        map.retain(|_, current| !Arc::ptr_eq(current, tunnel));
        map.len() != before
    }

    /// 代次守卫：**只有确认被取代过**才返回 false。
    ///
    /// 没在表里不等于被取代——刚连上、`register` 帧还没到的隧道也不在表里，
    /// 它必须能继续读下去，否则会在自报家门之前就被自己踢掉（实打实踩过：
    /// 表现是连接一建立立刻 `superseded tunnel closed`，宿主的注册帧永远发不进去）。
    pub fn is_current(&self, tunnel: &Arc<Tunnel>) -> bool {
        !tunnel.is_closed()
    }
}

/// 打一条带时间戳的日志。
pub fn log(message: impl AsRef<str>) {
    let now = chrono_like_now();
    println!("[{now}] {}", message.as_ref());
}

/// 不引 chrono，只要一个 `YYYY-MM-DDTHH:MM:SS.mmmZ` 形状的本地时间戳。
fn chrono_like_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // 从 1970-01-01 起算的日期。
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant 的 days→civil 算法。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 等待积压回落到低水位（供请求方向背压使用）。
pub async fn wait_for_low_water(tunnel: &Arc<Tunnel>, poll: Duration) {
    while tunnel.backlog() > TUNNEL_FEED_LOW_WATER_BYTES && !tunnel.is_closed() {
        tokio::time::sleep(poll).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tunnel() -> Arc<Tunnel> {
        let (tx, _rx) = mpsc::channel::<OutFrame>(16);
        Tunnel::new(tx)
    }

    #[test]
    fn ws_reservation_enforces_both_limits_without_adding_rejected_entries() {
        let tunnel = tunnel();
        let entry = || {
            let (phone_tx, _phone_rx) = mpsc::channel(1);
            WsPending { phone_tx: Some(phone_tx), opened: false, ready: false, queued: VecDeque::new(), queued_bytes: 0,
                phone_bytes: Arc::new(AtomicUsize::new(0)), last_active: Instant::now() }
        };
        let mut config = Config::default();
        config.max_ws_connections = 1;
        assert!(tunnel.reserve_ws(&config, 1, entry()));
        assert!(!tunnel.reserve_ws(&config, 2, entry()));
        assert_eq!(tunnel.ws_count(), 1);
        config.max_ws_connections = 2;
        config.max_pending = 1;
        assert!(!tunnel.reserve_ws(&config, 3, entry()));
        assert_eq!(tunnel.capacity_snapshot().0, 1);
    }

    /// 公用中转的核心：多台宿主同时在线，各占一个实例，谁都不顶掉谁。
    #[test]
    fn many_instances_coexist() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        let b = tunnel();
        let c = tunnel();
        assert!(slot.register("inst-a", a.clone()).is_none());
        assert!(slot.register("inst-b", b.clone()).is_none());
        assert!(slot.register("inst-c", c.clone()).is_none());

        assert_eq!(slot.online_count(), 3);
        assert!(Arc::ptr_eq(&slot.get_for("inst-a").unwrap(), &a));
        assert!(Arc::ptr_eq(&slot.get_for("inst-b").unwrap(), &b));
        assert!(Arc::ptr_eq(&slot.get_for("inst-c").unwrap(), &c));
        assert!(slot.get_for("inst-nope").is_none(), "没连上的实例必须是 None，不能随便挑一条");
    }

    /// 同一实例重连：新连接顶掉自己那条，别人不受影响。
    #[test]
    fn same_instance_reconnect_replaces_only_itself() {
        let slot = TunnelSlot::new();
        let a1 = tunnel();
        let b = tunnel();
        slot.register("inst-a", a1.clone());
        slot.register("inst-b", b.clone());

        let a2 = tunnel();
        let replaced = slot.register("inst-a", a2.clone()).expect("同一个实例重连要顶掉旧的");
        assert!(Arc::ptr_eq(&replaced, &a1));
        assert_eq!(slot.online_count(), 2, "顶掉的是自己那条，总数不变");
        assert!(Arc::ptr_eq(&slot.get_for("inst-a").unwrap(), &a2));
        assert!(Arc::ptr_eq(&slot.get_for("inst-b").unwrap(), &b), "另一个实例完全不受影响");
    }

    /// 被顶掉的旧连接晚一步走到清理分支时，**不能**把新连上的那条删掉。
    #[test]
    fn stale_tunnel_cleanup_does_not_remove_the_new_one() {
        let slot = TunnelSlot::new();
        let old = tunnel();
        slot.register("inst-a", old.clone());
        let new_tunnel = tunnel();
        slot.register("inst-a", new_tunnel.clone());

        // 旧连接这时才走到收尾。
        assert!(!slot.clear_if_current(&old), "它已经不是当前那条了");
        assert!(slot.get_for("inst-a").is_some(), "新连接必须还在");
    }

    /// 没带实例 id 的请求（手动输配对码）：零台没有可交的。
    #[test]
    fn sole_is_none_when_no_tunnel() {
        assert!(TunnelSlot::new().sole().is_none());
    }

    /// 只有一台时可以交出去——这是手动输配对码唯一能工作的情形。
    #[test]
    fn sole_hands_out_the_only_tunnel() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        slot.register("inst-a", a.clone());

        let picked = slot.sole().expect("只连了一台，应当交出去");
        assert!(Arc::ptr_eq(&picked, &a));
    }

    /// **两台在线时必须拒绝**。随便挑一台就是把 A 家的请求送进 B 家的电脑。
    #[test]
    fn sole_refuses_when_more_than_one_tunnel() {
        let slot = TunnelSlot::new();
        slot.register("inst-a", tunnel());
        slot.register("inst-b", tunnel());

        assert!(slot.sole().is_none(), "多台在线不能挑一条给出去");
    }

    /// 已断开的隧道不占名额：另一台正常断开后，剩下那台应重新变成「唯一」。
    #[test]
    fn sole_ignores_closed_tunnels() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        let b = tunnel();
        slot.register("inst-a", a.clone());
        slot.register("inst-b", b.clone());
        b.mark_closed();

        let picked = slot.sole().expect("断开的那台不算，应当只剩 a");
        assert!(Arc::ptr_eq(&picked, &a));
    }

    /// 正常断开只移除自己，别人的隧道一条都不许动。
    #[test]
    fn closing_one_tunnel_leaves_others_alone() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        let b = tunnel();
        slot.register("inst-a", a.clone());
        slot.register("inst-b", b.clone());

        assert!(slot.clear_if_current(&a));
        assert!(slot.get_for("inst-a").is_none());
        assert!(Arc::ptr_eq(&slot.get_for("inst-b").unwrap(), &b));
        assert_eq!(slot.online_count(), 1);
    }

    /// 断开清理按隧道指针删干净：这条连接登记过的所有键都要摘掉，不能只删第一个。
    #[test]
    fn clear_removes_every_key_bound_to_the_tunnel() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        slot.register("inst-a", a.clone());
        slot.register("inst-b", a.clone());

        assert!(slot.clear_if_current(&a));
        assert!(slot.get_for("inst-a").is_none());
        assert!(slot.get_for("inst-b").is_none());
        assert_eq!(slot.online_count(), 0);
    }

    #[test]
    fn control_frames_bypass_backlog_limit() {
        for frame_type in [
            t::HTTP_CANCEL, t::HTTP_PAUSE, t::HTTP_RESUME, t::WS_CLOSE, t::PING, t::PONG,
        ] {
            assert!(is_control_frame(frame_type), "{frame_type:#04x} 应当被放行");
        }
        for frame_type in [t::HTTP_CHUNK, t::HTTP_BODY, t::WS_TEXT] {
            assert!(!is_control_frame(frame_type), "{frame_type:#04x} 不该被放行");
        }
    }

    #[test]
    fn tunnel_ids_are_monotonic_within_a_tunnel() {
        let (tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(tx);
        assert_eq!(tunnel.alloc_id(), 1);
        assert_eq!(tunnel.alloc_id(), 2);
    }

    /// instanceId 挂在隧道自己身上：没自报家门前是 None，只认第一个，之后不许改成别的。
    #[test]
    fn tunnel_remembers_its_own_instance_id() {
        let (tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(tx);
        assert_eq!(tunnel.instance_id(), None, "还没 register 就没有身份");
        assert!(tunnel.bind_instance("   "), "空 id 不算拒绝");
        assert_eq!(tunnel.instance_id(), None, "空 id 等于没登记");
        assert!(tunnel.bind_instance("inst-a"));
        assert_eq!(tunnel.instance_id().as_deref(), Some("inst-a"));
        assert!(!tunnel.bind_instance(" inst-b "), "一条隧道不许改成别的实例");
        assert_eq!(
            tunnel.instance_id().as_deref(),
            Some("inst-a"),
            "被拒之后原身份不变（前后空白不算）"
        );
    }

    #[test]
    fn closed_tunnel_refuses_frames() {
        let (tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(tx);
        tunnel.mark_closed();
        assert!(!tunnel.send_empty(t::PING, 0));
    }

    #[test]
    fn send_refused_when_backlog_exceeds_limit() {
        let (tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(tx);
        tunnel.backlog.store(MAX_TUNNEL_BUFFERED_BYTES + 1, Ordering::SeqCst);
        assert!(!tunnel.send_empty(t::HTTP_END, 1), "数据帧该被背压挡住");
        assert!(tunnel.send_empty(t::HTTP_CANCEL, 1), "控制帧必须放行");
        assert!(tunnel.send_empty(t::PING, 1), "心跳帧必须放行");
        assert!(tunnel.send_empty(t::PONG, 1), "心跳回包必须放行");
    }

    #[test]
    fn register_returns_previous_tunnel_for_same_instance() {
        let slot = TunnelSlot::new();
        let first = tunnel();
        let second = tunnel();
        assert!(slot.register("inst-x", first.clone()).is_none());
        let previous = slot.register("inst-x", second.clone()).expect("应当返回被取代的那条");
        assert!(Arc::ptr_eq(&previous, &first));
        // 代次守卫看的是「这条有没有被标记关闭」，不是「它在不在表里」——
        // 刚连上、注册帧还没到的隧道也不在表里，它必须能继续读。
        assert!(slot.is_current(&second), "新连接的帧要能进来");
    }

    /// 宿主断线重连时会再发一次 `register`。那条连接仍然是当前那条，不能被
    /// 当成「被自己取代」而关掉。
    /// 重连之后旧连接收尾，**不能把新连接从表里删掉**。
    #[test]
    fn old_tunnel_teardown_after_reconnect_keeps_new_one() {
        let slot = TunnelSlot::new();
        let old = tunnel();
        slot.register("inst-x", old.clone());
        let new_tunnel = tunnel();
        slot.register("inst-x", new_tunnel.clone());

        // 旧连接这时才走到收尾（被顶掉之后）。
        assert!(!slot.clear_if_current(&old), "旧指针不该匹配到新连接");
        assert!(
            slot.get_for("inst-x").map(|t| Arc::ptr_eq(&t, &new_tunnel)).unwrap_or(false),
            "新连接必须还在表里"
        );
    }

    #[test]
    fn re_registering_the_same_tunnel_is_not_a_replacement() {
        let slot = TunnelSlot::new();
        let a = tunnel();
        assert!(slot.register("inst-x", a.clone()).is_none());
        assert!(
            slot.register("inst-x", a.clone()).is_none(),
            "同一条连接重报家门不该返回「被取代」"
        );
        assert!(slot.get_for("inst-x").is_some());
    }

    /// 插一条 SSE 占位，模拟「某台设备开了一条流」。
    fn push_sse(tunnel: &Arc<Tunnel>, id: u64, device: &str) -> mpsc::Receiver<crate::proxy::ResponseChunk> {
        let (chunk_tx, chunk_rx) = mpsc::channel(4);
        let (head_tx, _head_rx) = oneshot::channel::<HttpHead>();
        let mut pending = tunnel.pending.lock().unwrap();
        pending.insert(
            id,
            Pending::Http(HttpPending {
                sse: true,
                device: Some(device.to_string()),
                head_tx: Some(head_tx),
                header_deadline: None,
                idle_deadline: None,
                chunk_tx: Some(chunk_tx),
                queued_bytes: Arc::new(AtomicUsize::new(0)),
                paused_at: None,
            }),
        );
        chunk_rx
    }

    /// 按设备计数只数自己那台：别的设备、以及非 SSE 的请求都不算进来。
    #[test]
    fn sse_count_of_device_counts_only_that_device() {
        let tunnel = tunnel();
        push_sse(&tunnel, 1, "phone-a");
        push_sse(&tunnel, 2, "phone-a");
        push_sse(&tunnel, 3, "phone-b");
        assert_eq!(tunnel.sse_count_of_device("phone-a"), 2);
        assert_eq!(tunnel.sse_count_of_device("phone-b"), 1);
        assert_eq!(tunnel.sse_count_of_device("phone-c"), 0);
    }

    /// 新流顶旧流：顶掉的是这台设备**最早**那条，别人的一条都不动。
    #[test]
    fn take_oldest_sse_of_device_evicts_only_its_earliest() {
        let tunnel = tunnel();
        let _old_a = push_sse(&tunnel, 1, "phone-a");
        let _mid_a = push_sse(&tunnel, 2, "phone-a");
        let _b = push_sse(&tunnel, 3, "phone-b");

        let (victim, chunk, head) = tunnel
            .take_oldest_sse_of_device("phone-a")
            .expect("占满之后必须能顶掉一条");
        assert_eq!(victim, 1, "顶掉的是最早那条");
        assert!(chunk.is_some(), "已经开始写的流要把出口交出来收尾");
        assert!(head.is_some(), "还没等到 httpHead 的流同样要能就地失败");

        assert_eq!(tunnel.sse_count_of_device("phone-a"), 1, "只少了自己那条活动流");
        assert_eq!(tunnel.capacity_snapshot().0, 3, "旧写端退出前占位不能释放");
        assert!(tunnel.pending.lock().unwrap().contains_key(&victim));
        assert_eq!(tunnel.sse_count_of_device("phone-b"), 1, "别人那条原样在");
        assert!(tunnel.take_oldest_sse_of_device("phone-c").is_none(), "没占过的设备无可顶");
    }

    #[test]
    fn clear_ignores_superseded_tunnel() {
        let slot = TunnelSlot::new();
        let first = tunnel();
        let second = tunnel();
        slot.register("inst-x", first.clone());
        slot.register("inst-x", second.clone());
        assert!(!slot.clear_if_current(&first), "旧隧道不该清掉新隧道");
        assert!(slot.get().is_some());
        assert!(slot.clear_if_current(&second));
        assert!(slot.get().is_none());
    }

    /// 控制帧独立队列：数据通道塞满只挡数据帧，控制帧和心跳照旧进自己的通道。
    #[test]
    fn control_frames_have_an_independent_queue() {
        let (data_tx, mut data_rx) = mpsc::channel(1);
        let (control_tx, mut control_rx) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
        let tunnel = Tunnel::new(data_tx);
        tunnel.install_control_channel(control_tx);
        assert!(tunnel.send_frame(t::HTTP_BODY, 1, Payload::Bytes(vec![1])));
        assert!(!tunnel.send_frame(t::HTTP_BODY, 2, Payload::Bytes(vec![2])), "数据通道满了就该丢这一帧");
        assert!(!tunnel.is_closed(), "数据背压不许关隧道");
        assert!(tunnel.send_empty(t::HTTP_CANCEL, 3), "取消帧不该被数据背压挡住");
        assert!(tunnel.send_empty(t::PING, 0), "心跳帧走控制通道");
        assert!(control_rx.try_recv().is_ok());
        assert!(control_rx.try_recv().is_ok());
        assert!(control_rx.try_recv().is_err(), "控制通道里只有那两帧");
        assert!(data_rx.try_recv().is_ok());
        assert!(data_rx.try_recv().is_err(), "数据通道里只有那一帧");
    }

    /// 控制通道满说明写任务停摆：关链，不静默丢掉取消与心跳。
    #[test]
    fn control_queue_full_closes_the_tunnel() {
        let (data_tx, _rx) = mpsc::channel(1);
        let (control_tx, _control_rx) = mpsc::channel(1);
        let tunnel = Tunnel::new(data_tx);
        tunnel.install_control_channel(control_tx);
        assert!(tunnel.send_empty(t::HTTP_CANCEL, 1));
        assert!(!tunnel.send_empty(t::PING, 0));
        assert!(tunnel.is_closed(), "控制通道满了必须关链，不能静默丢心跳");
    }

    /// 滞留超时与投递探针：都是单调时钟判定，ping/pong 刷新的存活不顶用。
    #[test]
    fn stale_frame_and_delivery_probe_close_stale_links() {
        let now = Instant::now();
        let sojourn = Duration::from_millis(100);
        assert!(!frame_is_stale(now, now + sojourn, sojourn));
        assert!(frame_is_stale(now, now + sojourn + Duration::from_millis(1), sojourn));
        let after = now + sojourn + Duration::from_millis(1);
        assert!(!delivery_probe_stalled(now + sojourn, now, 0, false, sojourn));
        assert!(delivery_probe_stalled(after, now, 1, false, sojourn), "有数据挂着却没有有效投递");
        assert!(delivery_probe_stalled(after, now, 0, true, sojourn), "卡在写 socket 上同样算");
        assert!(!delivery_probe_stalled(now + Duration::from_millis(10), now, 1, false, sojourn));

        let (data_tx, _rx) = mpsc::channel(8);
        let tunnel = Tunnel::new(data_tx);
        assert!(tunnel.send_frame(t::HTTP_BODY, 1, Payload::Bytes(vec![1])));
        assert!(tunnel.send_empty(t::PING, 0));
        let (oldest, data_pending, writing, last_delivery) = tunnel.delivery_snapshot();
        assert!(oldest.is_some(), "有帧在队就该记下最早入队时刻");
        assert_eq!(data_pending, 1, "心跳不算待投递的数据帧");
        assert!(!writing);
        assert!(last_delivery <= Instant::now());
    }

    /// 背压暂停期间不误判死链；恢复后仍按原阈值判死。
    #[test]
    fn pong_watchdog_skips_while_read_side_is_backpressured() {
        let now = 100_000i64;
        let stale = now - 60_000;
        assert!(pong_watchdog_should_kill(now, stale, 45_000, false));
        assert!(!pong_watchdog_should_kill(now, stale, 45_000, true), "背压暂停时不能把没轮到读当成死链");
        assert!(!pong_watchdog_should_kill(now, now - 1_000, 45_000, false));
    }

    /// 积压 tick 不补发：Delay 模式下一拍只等一个完整周期，恢复重新武装也是一拍。
    #[tokio::test]
    async fn heartbeat_interval_is_delay_not_burst() {
        let period = Duration::from_millis(50);
        let mut interval = heartbeat_interval(period);
        interval.tick().await; // 首拍立即
        tokio::time::sleep(period * 4).await; // 攒下 3 拍
        interval.tick().await; // Delay 只把当前这一拍补上，不连发
        let before = Instant::now();
        interval.tick().await; // Burst 会立刻再来一拍；Delay 要等一整个周期
        let waited = before.elapsed();
        assert!(waited >= period / 2, "Delay 模式不许把积压 tick 连着打出来（实际 {waited:?}）");
        assert!(waited < period * 3, "也不许无限拖延（实际 {waited:?}）");
        // 恢复 / 重连时重新武装：下一个 tick 同样是一个完整周期之后。
        interval.reset_at(tokio::time::Instant::now() + period);
        let before = Instant::now();
        interval.tick().await;
        assert!(before.elapsed() >= period / 2, "重新武装后不能立刻打死新连接");
    }

    /// 1Mbps = 125000 字节/秒，桶容量 1 秒量；不够就一个令牌都不扣。
    #[test]
    fn token_bucket_capacity_and_refill_use_one_second_of_credit() {
        let rate = 125_000u64;
        let now = Instant::now();
        let mut bucket = TokenBucket::new(rate, now);
        assert!(bucket.try_take(rate as usize, rate, rate, now));
        assert!(!bucket.try_take(1, rate, rate, now), "满桶放完一分不给");
        // 400ms 补 40%：50000 字节。不能按 1024 进制补，也不能补满。
        let later = now + Duration::from_millis(400);
        assert!(bucket.try_take(50_000, rate, rate, later));
        assert!(!bucket.try_take(1, rate, rate, later), "补多少只能取多少");
        // 长时间不用也只补到容量，不会攒出无限突发。
        let much_later = later + Duration::from_secs(10);
        assert!(bucket.try_take(rate as usize, rate, rate, much_later));
        assert!(!bucket.try_take(1, rate, rate, much_later), "桶顶就是 1 秒量");
    }

    /// 开关默认关：就算配置里带着速率，一行令牌都不扣，现网自建中转照旧全速。
    #[test]
    fn public_relay_limits_default_to_unlimited() {
        let config = Config::default();
        assert!(!config.public_relay_limits, "默认必须关");
        let (tx, _rx) = mpsc::channel::<OutFrame>(16);
        let device = Tunnel::new(tx);
        assert!(device.take_device_bytes_with(10 * 1024 * 1024, &config));
        assert!(device.take_device_bytes_with(10 * 1024 * 1024, &config));
        assert!(
            device.send_frame_with_config(t::HTTP_BODY, 1, Payload::Bytes(vec![7; 1_000_000]), &config),
            "开关关着时数据帧不受限"
        );
    }

    /// 开启后每台设备自己的桶独立；读写两侧共用同一个桶，控制帧照旧不占额度。
    #[test]
    fn public_relay_rate_is_per_device_and_charges_both_directions() {
        let mut config = Config::default();
        config.public_relay_limits = true;
        let (tx, _rx) = mpsc::channel::<OutFrame>(16);
        let device_a = Tunnel::new(tx);
        let device_b = tunnel();

        // 读侧扣满 A 的桶，B 不受影响（按设备分桶，不是全局共享）。
        assert!(device_a.take_device_bytes_with(125_000, &config));
        // 一毫秒补 125 字节，这里要用明显大于补速率的量，别把 8 微秒的补充当成放行。
        assert!(!device_a.take_device_bytes_with(100_000, &config));
        assert!(device_b.take_device_bytes_with(125_000, &config), "另一台设备有自己那份额度");

        // 写侧（发往宿主）用的也是同一个桶：A 再发一帧大帧就被拒，心跳仍放行。
        assert!(!device_a.send_frame_with_config(
            t::HTTP_CHUNK, 1, Payload::Bytes(vec![7; 100_000]), &config
        ), "上行也要受同一个桶约束");
        assert!(device_a.send_frame_with_config(t::PING, 0, Payload::Empty, &config), "心跳不占额度");
        assert!(!device_a.is_closed(), "限流只拒这一帧，不关隧道");
    }

    /// 同设备重连接住旧桶余量：断一下不能把已经用掉的额度刷回来。
    #[test]
    fn public_relay_reconnect_carries_the_device_bucket() {
        let mut config = Config::default();
        config.public_relay_limits = true;
        let old = tunnel();
        assert!(old.take_device_bytes_with(125_000, &config), "先把这台设备的桶用完");
        let new_tunnel = tunnel();
        assert!(new_tunnel.take_device_bytes_with(100_000, &config), "新连接本来有满桶");

        let slot = TunnelSlot::new();
        slot.register("inst-a", old.clone());
        slot.register("inst-a", new_tunnel.clone());
        assert!(!new_tunnel.take_device_bytes_with(100_000, &config), "重连后不能刷出新额度");
        assert!(tunnel().take_device_bytes_with(100_000, &config), "别的设备仍是满桶");
    }

    /// 同一设备第二条连接上来时旧的那条当场关闭：任何时刻只剩一条，空连接同理由注册超时收尾。
    #[test]
    fn public_relay_keeps_only_one_live_tunnel_per_device() {
        let mut config = Config::default();
        config.public_relay_limits = true;
        let slot = TunnelSlot::new();
        let first = tunnel();
        let second = tunnel();
        assert!(slot.register_with_config("inst-a", first.clone(), &config).is_none());
        assert_eq!(slot.live_count_for("inst-a"), 1);
        assert!(Arc::ptr_eq(
            &slot.register_with_config("inst-a", second.clone(), &config).unwrap(),
            &first
        ));
        assert!(first.is_closed(), "被顶掉的旧隧道立刻关闭，不许两条并存");
        assert_eq!(slot.live_count_for("inst-a"), 1, "第二条接管后仍只有一条");
        assert!(!second.is_closed());

        // 别的设备一条都不动。
        let other = tunnel();
        slot.register_with_config("inst-b", other.clone(), &config);
        assert_eq!(slot.live_count_for("inst-b"), 1);
        assert!(!other.is_closed());

        // 开关关着时保持现网语义：顶掉但不在 register 里 kill，仍由 ws.rs 收尾。
        let off = Config::default();
        let slot_off = TunnelSlot::new();
        let a = tunnel();
        slot_off.register_with_config("inst-a", a.clone(), &off);
        slot_off.register_with_config("inst-a", tunnel(), &off);
        assert!(!a.is_closed(), "默认关时不改现有重连语义");
    }
}


#[cfg(test)]
mod heartbeat_tests {
    use super::*;

    #[test]
    fn heartbeats_bypass_backlog_limit_without_increasing_data_budget() {
        for kind in [t::PING, t::PONG] {
            let (tx, mut rx) = mpsc::channel(8);
            let (control_tx, mut control_rx) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
            let tunnel = Tunnel::new(tx);
            tunnel.install_control_channel(control_tx);
            tunnel.backlog.store(MAX_TUNNEL_BUFFERED_BYTES * 2, Ordering::SeqCst);
            assert!(tunnel.send_empty(kind, 0), "拥塞时心跳照旧放行");
            assert!(control_rx.try_recv().is_ok(), "心跳帧走控制通道，不被数据背压挡住");
            assert!(!tunnel.send_frame(t::WS_TEXT, 1, Payload::Bytes(vec![1])), "数据帧仍被背压挡住");
            assert!(rx.try_recv().is_err(), "数据帧没有挤进控制通道");
        }
    }
}
