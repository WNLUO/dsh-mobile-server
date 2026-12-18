# DSH 隧道协议 v2

手机通过 HTTPS/WSS 连接 Rust 中转，宿主插件主动连 `/tunnel` 建立出站 WSS 隧道。中转只转发 HTTP、SSE、WebSocket；移动端鉴权与配对由宿主处理。中转控制台可选启用，限制模式下在隧道握手前检查激活码。

每条隧道消息是一个 WS binary 帧：

```
[type: 1B][id: 4B 大端][length: 4B 大端][payload: length B]
```

`id=0` 表示控制帧；`id=N` 对应一条请求。JSON 载荷使用 UTF-8；二进制数据原样传输。

| type | 名称 | id | 载荷 | 用途 |
|---|---|---|---|---|
| 0x01 | register | 0 | JSON `{instanceId, name?, version?, license?, secret?, lanUrls?, lanCandidates?}` | 宿主登记实例；同一实例重连只取代自己。`version` 是宿主正在跑的三段插件版本：中转记录它，配置 `MIN_PLUGIN_VERSION` 时拒绝低于门槛或没报有效版本的宿主。`license` 供控制台准入复核；限制模式下它与宿主实例号（`instanceId`，握手头 `x-dsh-device` 同值）一起判：码没绑过设备时首次注册自动绑上，绑的是别的实例则回 `wsError` 拒绝并说明原因，控制台解绑后可重绑；没带 `instanceId` 的老宿主不落绑定。配置 `TUNNEL_REGISTER_SECRET` 时 `secret` 必须匹配。`name/lanUrls/lanCandidates` 是宿主附带的元信息，当前 Rust 中转不据此选路。**不发送 pairingCode** |
| 0x02 | registered | 0 | JSON `{ok, mirror, blobUpload?, licenseDevice?, licenseBoundAt?}` | 中转确认注册。`mirror` 是本节点的镜像口径：`false`（`MIRROR_CACHE=0` 的纯转发节点）表示收下整份镜像也只留凭据摘要、正文解析完就丢，宿主据此只推摘要帧（清单与工作区各只带 `ok`+`revision`、外加 `creds`）。老宿主只认帧类型、不读内容，多这个字段没有影响。`blobUpload` 是本连接的分片上传能力，见下节。`licenseDevice`/`licenseBoundAt` 是限制模式下这轮注册的绑定回执（绑到哪个宿主实例、何时绑的），未绑定时不出现 |
| 0x03 | updatePairing | 0 | JSON `{}` | 保留编号，宿主不再发送，中转不读取 |
| 0x04 | httpRequest | N | JSON `{method, path, headers}` | 手机请求头送到宿主 |
| 0x05 | httpBody | N | bytes | 请求体；空载荷表示结束 |
| 0x06 | httpHead | N | JSON `{status, headers}` | 宿主响应头 |
| 0x07 | httpChunk | N | bytes | 宿主响应体（含 SSE） |
| 0x08 | httpEnd | N | 空 | 响应结束 |
| 0x09 | httpError | N | JSON `{message}` | 上游错误 |
| 0x0A | wsUpgrade | N | JSON `{path, headers}` | 手机 WS 升级请求 |
| 0x0B | wsOpen | N | 空 | 上游 WS 已连接 |
| 0x0C | wsError | N 或 0 | JSON `{message, code?}` | `id=N` 表示上游 WS 错误；`id=0` 表示中转拒绝并即将关闭隧道。准入拒绝可只有 `message`；`code` 可为 `bad_register_secret`、`instance_mismatch`、`plugin_too_old`。版本拒绝附 `min` / `have` / `retryAfterMs`，宿主据此长退避；未知 code 仍按 message 显示拒绝原因 |
| 0x0D | wsText | N | bytes | WS 文本数据 |
| 0x0E | wsBinary | N | bytes | WS 二进制数据 |
| 0x0F | wsClose | N | 2B 大端 code + 可选 UTF-8 reason | WS 关闭，reason 最多 123 字节 |
| 0x10 | ping | 0 | 空 | 隧道应用层心跳 |
| 0x11 | pong | 0 | 空 | 隧道心跳应答 |
| 0x12 | pairRequest | 0 | JSON | 保留编号 |
| 0x13 | pairConfirm | 0 | JSON | 保留编号 |
| 0x14 | httpCancel | N | 空 | 取消上游 HTTP 请求 |
| 0x15 | httpPause | N | 空 | 暂停上游响应流 |
| 0x16 | httpResume | N | 空 | 恢复上游响应流 |
| 0x17 | sync | 0 | JSON | 宿主把整份镜像推给中转（会话清单 + 工作区 + 已签发设备凭据的 sha256）。转发路径不用它；中转只在宿主那条隧道不在时拿它兜底，`MIRROR_CACHE=0` 时收到就丢 |
| 0x18 | revokeAll | 0 | JSON | 保留编号 |
| 0x19 | revokeAllAck | 0 | JSON | 保留编号 |
| 0x1C | migrate | 0 | JSON `{"to":"<新中转地址>","at":<毫秒>}` | 宿主断开旧隧道之前登记「我搬到 `to` 了」；`to` 为空串表示撤销这条记录。当前中转已不再据此指路（地址由总控下发），此帧保留在类型表里以兼容宿主发送 |
| 0x1D | blobPut | 0 或 N | JSON：旧 `{scope, key, creds, cipher}`；协商分片/ack 见下节 | 宿主把用实例历史密钥（HK）加密好的历史 blob 推给中转：`scope` 为 `messages` 或 `file`，`key` 是 sessionId / fileId，`creds` 是本实例当前有效设备凭据的 `[{hash, expiresAt}]`（sha256 hex + 过期毫秒，供中转做拉取鉴权），`cipher` 是信封字节的 base64url。旧 `id=0` 仍发整包，`cipher` 为空串表示**只更新 creds/元数据**、不动已落盘的密文；旧链路上这一发没有回执。协商后 `id=N` 复用同一编号双向传片/回执；`credsAck:true` 的中转对空 `cipher` 也收非零 id，并回一条 `{ok,credsOnly,miss}`（见下节）。中转**只存密文、永不持钥、永不解密**；`BLOB_STORE` 关时旧控制帧仍直接忽略 |
| 0x1E | blobDelete | 0 | JSON `{scope, key}` 或 `{scope, keys:[...]}` | 宿主让中转删掉已推过的 blob（会话删除 / 归档清空 / 吊销全部）。只删这条隧道自己登记的 instanceId 名下的条目 |
| 0x1F | blobOffsetQuery | N | JSON `{}` | 查本连接保留的已落盘上传进度。中转用 `blobPut`（0x1D）同 id 回执，载荷带 `query:true`：有进度回 `ok:true,id,scope,key,offset,total,done`，没有回 `ok:false,error:"no blob upload in progress"`。老中转不认此帧也不回话，宿主按超时从零开始 |

0x1A / 0x1B 已退役：离线推送改由总控负责，中转不再转发。

帧编号与线格式常量的事实源是 `protocol-types.js`，载荷字段与行为以本文为准；保留编号仍要与插件一致，但 Rust 中转不会将这些旧业务帧当成配对或镜像指令处理。中转侧 60 秒收不到 pong 则断开隧道，宿主侧超时为 45 秒。

宿主按 `instanceId` 登记隧道，手机请求按 `X-Dsh-Instance` 分发；不存在的实例回 503。没带实例头时，仅在恰好一台宿主在线时转发，不会在多台宿主间猜测。中转自答 `/healthz`、`/status`、`/api/mobile/v1/health` 和 `GET /api/mobile/v1/blob/<scope>/<key>`（历史 blob 拉取，只在 `BLOB_STORE` 开时认领；关着时照常转发/404），其余路径按规则转发；控制台路由见中转服务文档。

## blob 分片上传

中转仅在 blob 仓库真实可用时，在 `registered` 中提供：

```json
{"ok":true,"mirror":false,"blobUpload":{"maxChunkBytes":49152,"maxBlobBytes":5242880,"ttlSeconds":604800,"credsAck":true}}
```

`maxBlobBytes` 是本节点配置的单条密文上限，示例为 5 MiB；`maxChunkBytes` 当前为 49152。两者均须为正的安全整数。`ttlSeconds` 是本节点按「最近一次访问」判过期的空闲时长（`BLOB_TTL_SECONDS`，示例为 7 天）：宿主按它算静置 blob 的续期节拍（TTL/3 再留余量），不再写死一个数。`credsAck` 为 `true` 表示空 `cipher` 的 creds-only 投放会回一条回执，见下。`blobUpload` 缺失、关闭或任一上限无效时，宿主不使用分片，继续发旧 `blobPut id=0`。旧整包语义保持不变。协商只对当前连接有效，断线或 stop 后清除，重连重新读取 `registered`。

分片仍用 `blobPut=0x1D`，宿主以非零 `u32` 递增 id 标识上传。每条隧道最多一条在途上传，blob 的未决回执表与 HTTP/WS 的 pending 独立，按帧类型与方向分流。宿主发片，中转以相同类型、相同 id 回 ack：

- 首片：`{scope,key,creds,offset:0,total,final,cipher}`。
- 后续片：`{offset,total,final,cipher}`，可省略首片的 `scope/key/creds`。
- 成功回执：`{ok:true,nextOffset,done}`。
- 失败回执：`{ok:false,nextOffset:0,done:false,error}`，`error` 为错误文字。

**creds-only 续期**：`credsAck` 为真的连接上，宿主把空 `cipher` 的 `{scope,key,creds}` 用非零 id 发给中转（回执只按非零 id 路由回上传机），中转以同 id 回 `{ok:true,credsOnly:true}`；目标不在（TTL 收了、中转重启过、实例被清）或写盘失败回 `{ok:false,credsOnly:true,miss:true}`，宿主清掉本地「已推」账、下一轮重推正文。老宿主仍在 `id=0` 上发空 `cipher`：中转照旧只更新元数据，回执发在 `id=0` 上但老宿主不读它。

`cipher` 是**每片独立编码**的 base64url。`offset`、`total`、`nextOffset` 与两个能力上限都按解码后的信封字节计量；宿主先切信封字节再分别编码，不能按 base64 文本截片。每片从中转上次确认的 `nextOffset` 接着发，`total` 固定且大于零，不超过 `maxBlobBytes`；解码后的每片非空且不超过 `maxChunkBytes`。非尾片必须满足 `offset + 片长 < total` 且 `final:false`；尾片必须满足 `offset + 片长 === total` 且 `final:true`。不允许零长上传或空尾片。

宿主一次只发一片，收到该片 ack 后才发下一片，每片服从既有字节背压并让出共享发送队列。成功 ack 的 `nextOffset` 只确认已写入临时文件的字节；`done:false` 不代表 blob 已发布。只有完整校验、预算接受和原子持久化发布全部成功，最终 ack 才返回 `done:true`，宿主据此清除 dirty。

失败 ack 会丢弃本次临时上传，旧的完整 blob 保持可读；宿主保留 dirty，由既有下一轮以新 id 从零重推，不做片内重传。断线或 stop 拒绝未决回执并清理临时上传，迟到的其他 id ack 忽略。

临时上传不再按片间空闲回收：连续90秒没有下一条上传命令只让 worker 停止等待，磁盘连续前缀和已 fsync 的 offset 连同一份元数据留在 worker 里，连同从首次建临时文件起算的过期时间（`BLOB_TTL`，默认30分钟）由独立清扫节拍到期清理。片间空闲不再丢进度，也不会让上传无限期占盘；隧道关闭仍立即清掉未完成的临时上传。

### offset 查询与续传

宿主开一轮新上传前先用 `blobOffsetQuery`（0x1F）非零 id 查一次。中转用 `blobPut`（0x1D）同 id 回 `query:true` 的回执：

- 有进度：`{query:true,ok:true,id,scope,key,offset,total,done}`。`offset` 是已 `write_all` 且 `sync_data` 的字节数，`done` 表示最终片已校验并提交发布。
- 无进度：`{query:true,ok:false,error:"no blob upload in progress"}`。

回执在写盘确认之后才发；已落盘的进度即使回执因背压或隧道关闭没发出去也仍然保留，下次查询拿得到。拒绝/非法片回 `ok:false` 且不推进 offset，查询看到的还是上次落盘位置。

宿主只在回执的 `scope`/`key`/`total` 都和本轮一致、`done:false` 且 `0 < offset < total` 时，复用回执里的 `id` 从该 offset 续传，首片仍带 `scope/key/creds`；`done:true` 只说明上一份已发布，新一轮仍从零开始，以免漏掉更新过的 creds。查不到进度、回执字段对不上，或老中转不认这个帧（超时无回话），都从零开始，整条上传不因此挂掉。每条隧道仍最多一条在途上传，新的从零上传会替换同隧道保留的旧进度。

## QUIC 试点（旁挂，不新增帧类型）

Rust 中转可以不开 `QUIC_PILOT`；显式打开后在同一 UDP 端口旁挂一条裸 QUIC 监听，与上面的 WSS 隧道并存。主链路（WSS/TCP 转发、准入、按实例分发）一个字节不变，绑定 UDP 失败只告警。

- ALPN 用专用值 `dsh-quic-pilot/1`；不开 0-RTT，不做 WebTransport，不做连接迁移。
- 一条 QUIC 连接上的**首条双向流**复用本表的 `register`（0x01，id=0）与 `registered`（0x02，id=0）两帧做试点握手：请求带 `instanceId` 与 `secret`，`secret` 与 WSS 的 `registerSecret` 同语义（没配放行并标 `tunnelAuth:"none"`，配了必须逐字节相同才标 `"secret"`）。这里不新增帧编号，帧表三处对齐的约定照旧。
- 首条流 3 秒内没完成握手，中转用应用错误码关连接，客户端据此回落 WSS；中转不改 WSS 行为。
- 之后的双向流只承载试点数据（预览、上传这类非关键通道），中转按流回显；控制与认证仍走 WSS，QUIC 连接不往 WSS 的隧道表里登记，也不接按实例分发。
- TLS 证书用 `QUIC_CERT_PATH` 指向一份含证书链与私钥的 PEM；没配就启动时自签一张临时证书，仅用于试点，客户端必须显式信任它。
- 试点只记四个计数：注册数、回退数、流数、错误；详细传输诊断后续接 qlog，目前不自建解析器。客户端接入状态见仓库根的 `docs/quic-pilot-plan.md`。
