# WFC peer v1 实验协议与审核边界

对应 #83、#84、#85、#88、#89 和 #96。原始总纲见 [规格](cross-machine-scheduling-v1.md)。本文记录当前实现，独立复核及 Windows 互通之前不宣布冻结。

## 来源与版本

本轮重新 fetch 的 main 为 7a8377a522b2e32d8d8182354bcaf622ad809ba0。R5 为 ea264aad2b04e1a13ef3a9ccf0abec8bed6d761a，包含 main 且另有 38 个提交，60 个文件增加 11032 行、删除 571 行。沿用 R5 的受管工位、路径扫描、Codex 目标校验、读回与历史输入防重。#81 的 556945ba8df213fe78ecf505af3feedbc853fc4c 与 R5 各自从 main 分叉，移植三项提交至 23f421b，保留 portable-pty 和签名 cleanup 中可选的自然退出值。纯本机命令不走 peer 数据库。

## 字节合同

- SSH 每帧为 4 字节大端无符号长度和 1 至 524288 字节正文。分片和粘包按长度还原。WSS 在 TLS 1.3 上每个二进制消息一帧，最大值相同。没有文本模式、明文回退或压缩。TLS 代理限透明 TCP 转发。
- 规范消息定义在 crates/peer/src/lib.rs 的 Serde 结构体及 Action 标记枚举，按声明顺序紧凑 UTF-8 JSON，扩展字段为按键排序的字符串映射。反序列化后要求重新编码的字节完全一致。拒绝重复键、非规范数字、替代转义、未知顶层字段、前后空格和 BOM。仅 extensions 接受未知可忽略项。当前为固定版本结构编码，未宣称 RFC 8785 互通。
- 签名使用 RFC 7515 Compact JWS 和 Ed25519，固定保护头 `{"alg":"EdDSA","typ":"wfc-v1+jws"}`，全部段为无填充 base64url。验签公钥来自本地核准卡，绝不按报文下载。离线运行 `cargo test --offline --locked -p wfc-peer`。tests.rs 固定种子 32 个 07 字节、字符串原号 "42" 的 JWS，并校验长度帧 00000003616263、错签、短读、重放与篡改。
- 直连两端先交换各 16 随机字节的 base64url 挑战。Proof 覆盖 version=1、mode、双方完整 Card、拨号角色、两次挑战及唯一关键能力 wfc-ledger-1。双方必须精确匹配，不做版本降级。会话号是拨号方 Proof 正文的 SHA-256。Turn 使用签名会话号、从 0 开始的连续 index、可空的独立签名 data 和 receipt。空 Turn 作心跳，单次最多各一件，拨号端每轮至少等待 300 ms。一次 SSH 读写预算 12 秒，TCP 单次读写 10 秒。双方都可以在任一轮发起业务。
- Event 依次携带 version、from、to、sender、recipient（双方密钥代次）、event、request、binding、scope、job、seq、issued、expires、action、extensions。scope 包含 project、scope、seat、role、generation。job 为 null 或 dispatch、round、attempt。标识符最多 96 个 ASCII 字母、数字、下划线或短横线。message 为保留类型的字符串或 1 至 2^53−1 整数。与原 worker 的 messageId 对应，本地 reply 另按同一 attempt 解析数字 id。首派不发本机 dispatch，回程绑定为发端、收端、请求号三元组的 SHA-256。报告路径和 owner token 不上网。
- issued、expires 为 Unix 秒。最长 86400 秒，最多提前 60 秒，过期拒绝。授权最长 86400 秒。任务与报告各 32768 UTF-8 字节，问题与回复 4096 字节，事件编码上限 110000 字节。每对端每方向最多 4096 条、32 MiB 正文，包含已结算历史。每份工位授权至多一个未退役派工。配额达到后停止写入，当前没有在线裁剪。收妥签名含 received（event）、digest（完整事件 JWS 的 SHA-256）、at。仅对应签名能把 sent 变为 peerReceived。

## 动作与证据

每次新请求用独立 request。重传保持全部签名字节不变。每个对端每方向按 event、request、seq 分别唯一。按未确认记录逐条扫描，每条间隔至少 3 秒，乱序到达不会用最大序号覆盖缺口。无显式范围协商，依赖 accepted 的事件先到时可能需要重新连接。发送方 queued 可取消，sent 已跨越发送边界。对端先提交 Inbox 和签名收据，再在下一轮发出。以下均适用上述期限。

| 动作 | 发件人和本机检查 | 结果 |
|---|---|---|
| probe | 配对双方，无 job | 仅网络收妥 |
| dispatch | 受权控制端，无 job，task 与 digest 一致 | ready → uncertain 意图 → running，回 accepted |
| accepted | 执行端，原 binding 有效 | 固定 job，不能替换 |
| status、reconcile | 持有查询权的控制端，已受理 | state 返回可选 exit 和 signal，不产生 worker |
| ask、done | 执行端，原 job 与 scope | 原号、问题或摘要快照。报告在本地无覆盖发布，saved 独立于聊天 |
| reply | 控制端，有 reply 授权，对应原 ask | 本机按原数字编号输入，独立请求重复回答拒绝 |
| ack | 控制端，有 ack 授权，原 done 或 ask | 原 WFC 已领取后才可推进 processed，返回 processed |
| close | 控制端，有 close 授权，原 job | 本地 completed 后回 closed，未知不重复关闭 |
| started、fault | 运行状态和原故障类别、退出值与原号 | 不传播原始日志，启动失败的远端映射仍待补齐 |

网络收妥、WFC 本地 received、聊天 intent / submitted / observed、队列 queued / queue_readback、业务 processed 和关闭证明独立。未知退出字段为 null，不把断线视为退出。进程树清空以原 WFC 签名票据为准。跨账本保护先写意图，外部副作用或回执不明保留 uncertain。检查原工位和日志，禁止用新号绕过。

| 诊断 | 策略 |
|---|---|
| unreachable | 拨号失败或受支持的网络超时，1 至 16 秒指数退避另加小于 500 ms 抖动，允许显式路由切换 |
| host_key、ssh_auth、session_rejected | 停止并检查主机、证书、节点或协议，不能自动切换 |
| unpaired_or_revoked、forbidden_scope、forbidden_action、grant_expired | 核对各端独立授权，不允许信任降级 |
| quota、busy、already_claimed、conflict | 核对存量、原号、工位和摘要 |
| host_refused_or_uncertain、readback_pending、cleanup_pending | 查原票据或原聊天，不自动重发输入 |
| report_conflict、snapshot_digest、path_escape | 留存原件并检查本地授权目录 |

对端目前只能看到部分细分错误，链路终止可能统一显示 session_rejected。磁盘错误由事务返回失败。时钟回退、还原旧备份与双拨竞态仍需独立故障注入。没有外部单调计数器，不可把旧库直接当作活跃节点恢复。

## 中继威胁模型

每个 Hub 使用独立状态和 TLS 证书，只服务一对预先钉住的客户端叶证书。客户端也验证 CA、服务名和叶证书摘要。目的邮箱由当前连接的对端决定，客户端无法指定 URL 或第三方地址。中继最多为每侧缓存 256 件，每件 base64url 后最多 230000 字节，24 小时到期，下一次轮询清理。客户端对已签事件或已签收据使用 RustCrypto crypto_box 0.9.1 的 libsodium sealed box 兼容实现，X25519 临时密钥与 XSalsa20-Poly1305。签名独立使用 ed25519-dalek 2.2。接收者解密后仍须验签、核对密钥代次和本机授权。中继暂存只记 relayStored 审计，端点保留原件。重复轮询复用缓存密文，收到持久化结果后再申请移除。

服务端被攻破会泄露证书身份、时序、密文大小和端点活动，也能阻断、复制、重排或删除传输。静态收件人私钥失陷时历史留存密文可能解密，无长期前向保密保证。离线撤权只能在本地同步后生效。旧密钥不保留解密能力，轮换前排空，无法解密的消息须人工对账。中继数据库与端点数据库不得混用。尚未完成独立审查、低阶公钥及跨实现向量检查、恶意邮箱压力测试，禁止用于生产数据。
