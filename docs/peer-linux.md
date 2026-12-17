# Linux 跨机调度实验手册

仅用于隔离开发验证。代码基于 R5 和 #81。详见[字节合同、限额和威胁模型](peer-protocol.md)。当前支持同一个 wfc 二进制的 peer 子命令。常规本机派发仍使用原入口。网络进程不启动工位，执行方单独运行本地 worker，控制端单独运行 watch。未提供任意命令、远程路径、端口转发或模型凭据同步。

## 安装与停用

Linux x86_64、glibc、OpenSSL 3、libz、libzstd、libgcc。可用 ldd 在受信构建上核对。受管工位另需 Linux openat2、bwrap、用户和网络等命名空间、cgroup v2 委派、用户服务或显式 WFC_BUNDLED_CGROUP_ROOT。原始命令模式还需内核 CONFIG_PROC_CHILDREN。运行普通用户，不向网络暴露管理端口。首次使用选择不在任何工位、共享系统挂载和控制器状态内的真实私有目录。各端和中继分别设置不同目录，禁止共享文件系统。

```sh
umask 077
export WFC_PEER_HOME="$HOME/.wfc-node"
install -d -m 700 "$WFC_PEER_HOME"
wfc peer init
wfc peer offer
```

独立可信通道核对双方输出的 fingerprint。将对方 offer 字段的裸 JWS 字符串保存在本地短期文件，10 分钟内各自运行以下操作，示例两端均使用本地别名 other。节点卡、别名和原号绑定，不允许覆盖已有卡。已导入的节点不能在同一库重复配对。单张 offer 并未绑定指定的导入库，须保护配对渠道。

```sh
wfc peer add other /private/offer "$VERIFIED_FINGERPRINT"
wfc peer list
```

### SSH

B 使用独立普通账号和专用密钥。受信管理员验证 sshd 生效配置和下列 authorized_keys 限制。密钥无其他登录路径，禁止用户可写启动脚本和客户端传入环境。示例路径须替换成本机绝对路径。远端服务还会检查原请求与 PTY。客户端无法仅凭握手证明对方 sshd 配置，须先由管理员核验。

```text
Match User wfc-link
    AuthenticationMethods publickey
    DisableForwarding yes
    PermitTTY no
    PermitUserRC no
    PermitUserEnvironment no
    ForceCommand /usr/bin/env WFC_PEER_HOME=/home/wfc-link/.wfc-node WFC_PEER_ALIAS=other /opt/wfc/wfc peer serve --stdio
```

```text
restrict,command="/usr/bin/env WFC_PEER_HOME=/home/wfc-link/.wfc-node WFC_PEER_ALIAS=other /opt/wfc/wfc peer serve --stdio" ssh-ed25519 PUBLIC_KEY
```

A 安装 OpenSSH 客户端，在已带外核准主机密钥的 known_hosts 中登记地址与端口。A 写入 $WFC_PEER_HOME/other.json，私钥与文件均 0600。禁止从未知地址自动接受主机密钥。

```json
{"mode":"Ssh","target":"wfc-link@server.example","port":22,"identity":"/private/peer_ed25519","known":"/private/known_hosts"}
```

### 原生 WSS

两端各用独立的 CA 签发叶证书和 PKCS#8 私钥。服务端证书的 SAN 包含 server，服务端和客户端分别要求 serverAuth、clientAuth。pin 为对端叶证书 DER 的 SHA-256 小写十六进制，可用 `openssl x509 -in remote.pem -outform DER | sha256sum` 核对。两端 other.json 使用本端证书、私钥和对方 pin。B 的 addr 为本机明确监听地址，A 的 addr 为 B 的实际数字地址和端口。不得使用公开测试私钥。四层代理转发原始 TLS 字节，空闲超时大于心跳和故障重试窗口。不支持终止 TLS 的反向代理。

```json
{"mode":"Wss","tls":{"addr":"192.0.2.10:9443","server":"server.example","ca":"/private/ca.pem","cert":"/private/local.pem","key":"/private/local.key","pin":"REMOTE_DER_SHA256"}}
```

B 前台执行 `wfc peer listen other`。停止监听用进程管理器终止该命令。证书替换时先停用旧连接，在双方更新受信根和 pin，核对新证书用途与期限后重启。没有在线 CRL/OCSP 管理。

### 实验中继

独立账号 R 使用新 WFC_PEER_HOME，不运行 init。R 的 other.json 使用 mode Hub，tls 填 R 的服务证书、私钥、客户端 CA 及 A 的 pin，顶层 second 填 B 的 pin。A、B 各自用 mode Mailbox，tls 填本机客户端配置及 R 的 pin。两端必须事先互相配对。R 运行 `wfc peer relay other`，A、B 各运行 connect。每个独立中继库限一对固定证书，重新绑定需先排空并保留旧库。不得让 R 接触端点私钥。流量元数据可见，待独立安全复核。

### 拨号、恢复与切换

```sh
wfc peer doctor other
wfc peer connect other --detach
wfc peer probe other
wfc peer status other
wfc peer audit other
wfc peer disconnect other
```

doctor 只检查部分本地前提，probe 收到 peerReceived 才证明对端持久收妥。detach 返回进程号，使用 list 确认实际活动。建议用用户级服务管理前台 connect，独立设置环境文件和 UMask=0077，避免在认证拒绝后无限重启。只用本机显式选定的节点和路由。默认单条，拨号端可把配置改为按优先级排列的 1 至 8 个 JSON 路由对象数组。仅明确网络不可达时依次重试。证书、主机密钥、握手、撤权或不明断开时检查两端日志。手动切换时双方 disconnect，确认旧租约退出后改配置并重连。异常退出租约最多保留约 30 秒。禁止通过删除账本解决 busy。

## 工位与回程

B 先按 [R5 受管工位](../README.md#linux-受管工位) 建好独立 WFC_STATE、真实绝对路径 WFC_WORKSTATION_CONFIG 和 .wfc-policy.json，使用固定 Codex、无网络工位及当前 owner 凭据。策略必须与下列 seat、scope、role 对应。本机操作者负责核验项目与策略文件的对应关系。不要在 worker 服务环境里使用来自对端的配置。两端用相同的 scope.json，示例仅批准一个顶层工位。

```json
{"project":"demo","scope":"demo","seat":"review","role":"review","generation":1}
```

B 生成 grant.json，expires 替换为未来 24 小时内的 Unix 秒。每次修改增加 generation。授予 dispatch 即允许该工位执行，reply、close、ack、status 分别授权。

```json
{"scope":{"project":"demo","scope":"demo","seat":"review","role":"review","generation":1},"expires":0,"reply":false,"close":true,"ack":true,"status":true}
```

B 运行 `wfc peer grant other grant.json` 和独立的 `wfc peer worker other`。A 运行以下操作。文件从 A 本地读取，后续参数均为本地 status 输出的事件号。issue 示例中的 --node 形式尚未接入。反向派工时先给 A 配置它自己的工位、凭据和 grant，B 在已有连接上执行相同控制命令。

```sh
wfc peer dispatch other request-001 scope.json brief.md
wfc peer wait other
wfc peer query other "$ACCEPTED_EVENT"
wfc peer reply other "$ASK_EVENT" answer.txt
wfc peer process other "$DONE_EVENT"
wfc peer ack other "$DONE_EVENT"
wfc peer close other "$ACCEPTED_EVENT"
```

wait 是本地即时读取，可能显示不可信正文。status 只列元数据。原始 WFC 执行记录留在 B。B 可不用 worker，按顺序手工 process 入站派发事件、collect 出站 accepted 事件、process 入站 ACK 或 close 事件。A 处理报告时在私有目录内按 binding 的 SHA-256 生成 .md 文件并且不覆盖。已由 watch 保存时无需重复 process。ACK 后查 A 的 processed 事件和 B 本地 status，关闭后核对 closed 与原 WFC 签名清理凭据。

### 聊天与 Windows 交接

在发端当前已持有 scope 租约的原顶层聊天运行 `wfc peer bind other "$DISPATCH_EVENT" "$CODEX_THREAD_ID"`，专用端点可追加绝对 socket 路径。该端必须持有自己的 WFC_STATE、当前 owner 令牌和 CODEX_HOME。仅显式追加 --queue 使用队列，不能与专用 socket 同用。独立启动 `wfc peer watch other`，或对单条回报执行 `wfc peer wake other "$DONE_EVENT"`。复查已提交项时仅读回，不自动再次输入。queue_readback 不证明原线程处理。无受信共享服务时保留 wait 和人工 ACK。绑定不能被对端指定或覆盖。

Windows 需移植 Linux 的私有目录、进程生命周期、路由和本地控制适配，复用 R5 的 Windows 套接字身份核验。使用 tests/peer.py 的 test_chat_fixture 核对数字或文本原号、受管 scope、owner 代次、目标路径、clientId 和提交正文摘要。该用例向独立库写入合成的解码后事件，只验本地交接。#82 真机另需两条隔离顶层聊天，记录 Desktop 版本、共享服务实际持有的线程、Linux 完成、原线程无用户输入自动续轮及读回、Linux 同号 processed，重复忙时、断网、重启、旧 owner 和错误目标；无真实证据保持开放。

## 运维

- 可取消尚未发送的本地意图，命令为 `wfc peer cancel other EVENT`。已出站的原号须对账。检查 audit 中 intent 摘要和操作系统证据；仅独立证实未发生时使用 `wfc peer resolve other EVENT not-sent DIGEST EVIDENCE_FILE` 退役旧意图，不自动重发。已发生但本地票据不全时保留 uncertain 和原库。
- disconnect 不清理工位。revoke 使旧授权、连接与待发动作失效。已运行任务交由本地控制器按原工位策略继续、撤销或关闭，须检查原清理证据。紧急撤权时同步撤销 SSH/TLS 访问并冻结本地 worker。重配对使用新身份和空目录，旧别名记录留存。
- 正常密钥轮换先排空。执行 rotate，将 rotation 字段裸 JWS 带外交给对方；对方核对新指纹并执行 `wfc peer update other FILE FINGERPRINT`。重新授予权限。丢失密钥时撤销旧身份、带外建立新节点。离线旧动作不可自动恢复。
- 停止 watch、worker、connect、listen 和 relay，确认无进程后备份整份私有目录及本机 WFC 状态，含日志、报告、SQLite 辅助文件、原号和审计。备份含密钥，需本地加密保护。升级前在隔离副本验证。新版本拒绝未知 schema。回滚时保留新版待决账本，旧版本仅运行其支持的纯本地功能。不得把过时备份和在线原件同时接入。卸载时停服务、撤销两端访问、清点未决单并保留审计。
