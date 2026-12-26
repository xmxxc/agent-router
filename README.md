# agent-router

开发接手请先看[四阶段路线与验收](docs/roadmap/README.md)和 [GitHub 总纲 #100](https://github.com/xmxxc/agent-router/issues/100)。路线中尚未通过现场验收的能力仅为开发目标。

Rust 版 `wfc` 在同一个可执行文件中提供命令行和终端内核。上层通过私有标准输入输出协议启动终端、写入按键、调整大小、读取当前画面并关闭进程。编译需要本仓、Rust 1.96.1、Zig 0.16.0、Python 3.12 和平台链接器。首次构建会取回 Cargo 和 Zig 的固定依赖。

Windows 开发版支持 [WFC 托管 Codex 聊天](docs/roadmap/01-5.md)。用 `wfc codex start` 自动创建原生线程，`history` 按 ID 查历史，`resume` 在原工作目录续聊。此入口使用只读沙箱，和 Desktop 已打开的聊天分开验收。

在已打开的 Windows Codex Desktop 项目中，使用 `wfc codex delegate --title "WFC · 检查测试遗漏" --task task.md` 派出一个有标题的只读子任务。命令从环境识别原聊天，自动提交成功报告并等待队列投递。让终端进程继续运行，总控结束本轮，收到回执后核对并确认。详见[单条命令派工与限制](docs/roadmap/02-5.md)。

给上述命令加 `--questions` 可让子任务中途请示一次。原聊天用 `wfc reply 数字问题号 "答复"` 继续同一子会话，完成时再唤醒。运行中从发起聊天执行 `wfc codex cancel 派工号` 请求取消。接手前先确认停止状态。

Windows 开发版可为单个只读任务指定模型和推理强度。例如 `wfc codex delegate --title "WFC · 核对回执" --task task.md --model MODEL --effort high --questions`，将 MODEL 换成该宿主支持的模型 ID。两个选项均可单独使用，省略时沿用宿主设置。先在 `wfc --help` 的 delegate 行确认支持。用 `wfc status --dispatch 派工号` 查看 codexTask 中的 requestedModel、requestedEffort 和宿主确认的 model。详情见[单次选模](docs/roadmap/02-5.md#单次选模)。

### Windows 开发版的可写派工与多轮问答

在已获准写入的 Git 工作树根目录中，先看 `wfc --help` 的 delegate 行。默认只读。以下示例会修改当前工作树，最多请示两次。

```powershell
wfc codex delegate --title "WFC · 修复回归" --task task.md --workspace-write --max-questions 2
```

任务文件写清允许改动的文件和验收条件。文件清单是给模型的指示，写入权限以工作区为单位。WFC 只接受已有的主仓库信任，启动与续轮都会核对。不会代替用户通过审批。选项、限制及验收见[第三阶段](docs/roadmap/03.md)。仅需问一次时仍可用 `--questions`，两个问答选项不能同时使用。

如果要等明天再回答，派工时加 `--park-questions`。子任务提问并投递成功后，命令返回 `parked: true`，可以关掉终端。稍后回到原总控，用 `wfc codex pending` 找到问题，在原目录执行 `wfc reply 数字问题号 "答复"`。回复命令会运行到下次提问或结束。由总控发起回复时，保留进程并结束当前回合，以便接收下一次回报。默认只读、可问一次，可另加 `--max-questions 2`。操作示例和中断时的处理见[晚点回答](docs/roadmap/03.md#晚点回答)。

## Linux x64

在装有 C 链接器、pkg-config、zlib 和 OpenSSL 开发包的 GNU/Linux 上，从仓库根目录运行下列命令。先将 Zig 0.16.0 放入 PATH，或用 ZIG 指定可执行文件的绝对路径。

```sh
rustup toolchain install 1.96.1 --profile minimal
python3 tools/prepare.py
export WFC_BUILD_ID="$(git rev-parse HEAD)"
cargo build --release --locked --target x86_64-unknown-linux-gnu
cargo test --workspace --release --locked --target x86_64-unknown-linux-gnu
./target/x86_64-unknown-linux-gnu/release/wfc --version
python3 tools/smoke.py target/x86_64-unknown-linux-gnu/release/wfc --kernel
python3 tools/collect_notices.py x86_64-unknown-linux-gnu target/bundled-notices
```

## Windows x64

在带 Visual Studio 2022 C++ Build Tools 和 Windows SDK 的 x64 Developer PowerShell 中运行。使用 MSVC 版 Rust，PATH 中应有 Python 3.12 和 Zig 0.16.0。原生 CI 在 windows-2022 上从本仓构建，复制产物到含空格的目录，再运行相同的终端往返测试。通过后另行检出固定的 WFC 测试树，执行六项原生生命周期验证。[Windows 验证工作流](.github/workflows/kernel.yml)

```powershell
rustup toolchain install 1.96.1-x86_64-pc-windows-msvc --profile minimal
python tools/prepare.py
$env:WFC_BUILD_ID = git rev-parse HEAD
cargo +1.96.1-x86_64-pc-windows-msvc build --release --locked --target x86_64-pc-windows-msvc
cargo +1.96.1-x86_64-pc-windows-msvc test --workspace --release --locked --target x86_64-pc-windows-msvc
./target/x86_64-pc-windows-msvc/release/wfc.exe --version
python tools/smoke.py target/x86_64-pc-windows-msvc/release/wfc.exe --kernel
python tests/windows_product.py target/x86_64-pc-windows-msvc/release/wfc.exe
python tools/collect_notices.py x86_64-pc-windows-msvc target/bundled-notices
```

prepare 校验并解出仓内的 Ghostty 源码包，校验 zlib 下载字节和 Zig 包哈希。已有原始 zlib 源包时可传入 `--zlib-archive <文件>`。其他 Zig 依赖按 Ghostty 的 .zon 清单校验内容，Rust 依赖按 Cargo.lock 校验。许可证输出目录须为新目录。

Windows 上的 Codex 派发默认使用 bundled。由原聊天中的 PowerShell 为本次派发的 scope 注册 relay。默认 relay 需要原聊天已接入可访问的共享 Codex app-server，并由该服务持有原线程。使用专用服务时，给 relay 传入与聊天相同的绝对套接字路径 `--codex-socket PATH`。Codex 0.172.0 的私有进程内聊天没有公共控制入口。初次连接失败或原线程未加载时，原号仍可由 `wait` 领取。显式指定 `--queue` 时，relay 从 PATH 启动 `codex.exe` 的队列命令。派发用 `--launch-config` 选择 worker 的 Codex 程序和进程级配置。

```powershell
$env:WFC_STATE = "$env:LOCALAPPDATA\agent-router\native state"
wfc relay --codex --scope demo --detach --for 600
$run = wfc dispatch --host codex --scope demo --launch-config "host config.json" --task "task brief.md" --cwd . --report "worker report.md" | ConvertFrom-Json
wfc status --dispatch $run.dispatch
wfc ack $messageId
wfc close $run.dispatch
```

收到回报后，将其中的 `messageId` 交给 `ack`。关闭按派发号定位此次 Job Object，已确认的回执包含 `jobActiveProcesses: 0`。启动结果不明时，`status` 保留派发证据并显示 `backendResult: uncertain`。

### Windows OpenCode 原生会话（开发版）

[第二阶段](docs/roadmap/02.md) 支持 Worker 提问后在同一原生会话继续。总控用 `wfc reply 数字问题编号 "B"` 作答。已接收的回答启动下一轮后，原问题自动记为 processed。收到完成或停止通知时，处理后用 `wfc ack 消息号` 逐条确认。问题的数字 `id` 和回执的 `messageId` 用途不同。要让同一托管总控先接提问再接结果，可用 `wfc codex start "准备接收两次回报" --wait-turns 2`。此命令保持线程在线，投递仍需 relay，回答和确认仍需由总控或操作者执行。

[第一阶段验收记录](docs/roadmap/01.md) 包含真实 Desktop 唤醒和两次 DeepSeek 续聊结果。当前实例通过显式队列回报。保持原聊天打开，在同一 CODEX_HOME 下把 Desktop 自带 codex.exe 所在目录放在 PATH 首位。在允许后台脱离的环境中，为每个任务选择独立 scope 并先启动 `wfc relay --codex --queue --scope SCOPE --detach --for 600`，派工时传入相同的 `--scope SCOPE`。如果 Windows Job 拒绝脱离，可在同用户的独立 PowerShell 中运行前台 `wfc relay --codex-thread UUID --queue --scope SCOPE --for 600`。使用实际发起线程的 UUID。只在确认未发出时切换投递方式。received 只说明已经领取，处理完成后原聊天还需按原号 ack。

使用支持 `api --standalone session.create` 与 `run --standalone --session` 的 OpenCode 2.x，已在 2.0.12 验证。R5 安装包尚无此入口。请在允许后台进程运行的普通 PowerShell 中，使用可信项目和已配置的模型。OpenCode 沿用自身权限配置，WFC 不提供 Codex 沙箱。

```powershell
$job = wfc dispatch --host opencode --scope SCOPE --cwd . --task task.md --report reports/review.md | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw "请检查派工错误及已有记录" }
$row = (wfc status --dispatch $job.dispatch | ConvertFrom-Json).dispatches[0]
$row | Select-Object dispatch,cwd,hostSession,worker
```

默认只给出任务路径，OpenCode 需要能读取该文件。如果任务是可以分享的 UTF-8 Markdown，想直接提供正文，先检查 `wfc --help` 的 dispatch 行，再给上面的派工命令加 `--attach-task`。Windows 开发版会让 OpenCode 2.0.12 在第一轮用 `--file` 发送这份文件。**正文会交给所选模型并保留在原生聊天中**，请先去掉密钥和私人信息。回复和接手续聊不会再次附加。写报告、执行 `ask` 和 `done` 仍需原有权限。详见[附件实测和限制](docs/roadmap/03.md#把任务正文交给-opencode)。

WFC 从 PATH 查找原生 opencode.exe 或 npm 的 @opencode/cli。也可用 `--launch-config` 为 hosts.opencode.command 指定绝对 exe 路径。使用 `--model provider/model#variant` 选择模型和推理档位。每次 dispatch 新建独立会话。检查 Worker 已结束且无其他写入者后，回到原机器、同一项目目录和同一 OpenCode 配置下执行以下命令。

```powershell
if (!$row.hostSession) { throw "尚无已确认的原生会话" }
Set-Location -LiteralPath $row.cwd
opencode session list --standalone --format json
opencode --standalone --session $row.hostSession
```

hostSession 表示创建回执与启动已核实。任务完成另看报告及消息。opencodeRequest 是启动请求，异常启动后可能只留下空会话。opencodeProfile 是配置来源摘要，不可用作授权或恢复凭据。不要按时间选最近一条。

运行 `python tests/windows_opencode.py PATH_TO_WFC_EXE` 验证错误会话与进程清理。运行 `python tests/windows_opencode_native.py PATH_TO_WFC_EXE PATH_TO_OPENCODE_EXE` 使用临时配置和本机模拟模型验证原生列表、按 ID 续聊和历史隔离。两者都不验证 Desktop 自动唤醒。

## 运行和接入 WFC

直接运行 `wfc` 或 `wfc --help` 会列出工作流命令。Linux 和 Windows 支持后台派发、状态查询与按编号关闭，预留命令返回退出码 2。`wfc --version` 显示 Rust 标识、包版本、目标平台、构建类型和编译时的 `WFC_BUILD_ID`（未设置、为空或仅含空白时，使用本地构建时间的 Unix 纳秒数）。

Linux 公开入口按宿主和后端派发，例如：

```sh
wfc dispatch --host codex --task task.md --cwd . --report reports/04-review/r1.md
wfc status --active
```

Linux 宿主派发默认使用同一可执行文件中的 bundled 后端。普通登录用户可直接派发，wfc 通过该用户的 systemd 管理器为每次派发启动一个临时 guardian 服务。派发命令返回后 worker 继续运行，关闭后 guardian 结束并释放此次服务。也可以设置 `WFC_BUNDLED_CGROUP_ROOT`，使用已授权给当前用户的可写 cgroup v2 委派子树。两种方式都要求内核支持 `cgroup.kill` 和创建、迁入子组。用户管理器或委派不可用时会显示诊断。客户端重开后，可按原派发号、attempt 和票据查询、回报和关闭。

工位内的 bundled 派发若在启动前检查阶段报 `bundled_delegation_unavailable`，可由有权查询该状态目录的一方运行 `wfc status --dispatch ID`，使用错误中给出的派发号。该记录的 `create.result` 为 `definitely-not-sent`，`worker.state` 为 `not_started`，表示本次子任务尚未启动。工位应在原有回报中说明子任务需求，由已授权的宿主控制器核对项目、目标工位、任务和运行时授权后发起新的派发。宿主控制器按新派发的标识跟踪子任务，并按该子任务实际返回的消息号确认回报。

宿主可选 codex、opencode 或 claude，`--launch-config` 或 `WFC_LAUNCH_CONFIG` 指向包含 env 和 hosts 的 JSON 配置。每个宿主可指定 command、runtime 参数数组及 env。完整参数见 `wfc dispatch --help`。

旧 tmux 派工和消息作为只读历史保留。用 `wfc status` 或 `wfc status --dispatch ID` 查看原消息号、轮次、报告和持久回执。在线情况显示未知，已绑定的退出凭据仍可显示退出码。已退役轮次的消息不会被重新领取或确认，点名回收只提供只读预览。

Linux 也支持 Herdr 0.9.5（协议 22）。先启动自己的 Herdr 服务，再把仅当前用户可访问的 socket 绝对路径交给派发命令。也可用 `WFC_HERDR_ENDPOINT` 指定，命令行优先。

```sh
wfc dispatch --host codex --backend herdr --herdr-endpoint "$socket" \
  --task task.md --cwd . --report reports/review/r1.md
wfc status --dispatch "$dispatch"
wfc herdr-reconcile "$dispatch" --pane "$pane" --terminal "$terminal" \
  --actor operator --evidence "已核对目标工作区和终端"
wfc close "$dispatch"
```

`status` 的 `backendHandle` 保存单元标识、原服务和写者的进程身份。服务失联时，`backendAlive` 为 null。显式补绑可附 `--workspace`；服务、映射或根写者改变时还需 `--old-writer-evidence`。成功回执中的 `audit` 对应该 dispatch 的审计事件编号。`status` 可查到经办人、证据和本轮 attempt。补绑保留输入认领，关闭只操作绑定的 pane，并核实已记录写者均已退出。服务重启或仍有写者存活时，Herdr 的关闭回执会给出 `result: uncertain` 及原因。若首次投递回执丢失，进程可能仍在线，本轮状态保持 unknown，等待生命周期裁决。

实际请求关闭前，`wfc` 会在该派发的 `audit` 中持久保存关闭意图、目标 pane 和当时已知的写者。`status --dispatch ID` 中的 `closePending: true` 表示这次关闭仍待确认。此时输入与补绑会被拒绝；再次运行 `close ID` 只查询原单元，确认原 pane 消失且已记录写者全部退出后返回 completed。若连接在任何请求字节写入前失败，该次操作记为 definitely-not-sent，允许下一次关闭重新发送。

关闭意图与新的 `done` 消息串行提交。首次回报按当前 dispatch、round 和 attempt 核对关闭记录。关闭待确认或已经确认时，同一键和报告可重取原消息号，新完成记录会被拒绝。待确认的派发始终列在 `status --active` 的 `dispatches` 中。已确认的任务结果（包括原失败退出码）继续显示，`closePending` 单独表示资源关闭进度。启动回执读取出错时，状态查询在 `launchDiagnostic` 中保留原因；已核实的关闭归档继续提供本轮结果和资源状态。对有根进程的绑定，归档须与当前绑定的根 PID 和创建标识一致，当前绑定可以记录更多后来发现的写者。归档身份异常时，`backendDiagnostic` 说明原因，资源关闭保持待确认。可信的启动回执仍能提供 worker 退出码。停机证明须为非空白文本，且绑定中已无任何写者。旧归档的 worker 结果损坏时，`closeWorkerDiagnostic` 保留原因，已核实的资源状态仍为已关闭。

Herdr 首轮派发、底层输入测试和补绑使用独立 Rust 状态目录中的无主 scope。若随后认领该 scope，回复和关闭须使用当前 owner 凭据。状态目录中出现 Python `router.db` 时，Herdr 操作须先完成旧库和 owner 身份迁移。受控服务联验可用 `python3 tests/herdr_public.py /path/to/herdr target/release/wfc -v PublicLifecycle.test_reclaim_uses_verified_herdr_close_and_keeps_sibling`。通过 `--herdr-backend` 向同一 `wfc` 的标准输入提供 `{"op":"submit","dispatch":"…","round":1,"attempt":"…","text":"…"}`，可验证投递认领与回执丢失后的处理。

总控用 `wfc reply MESSAGE "回答"` 将回复送入原 worker 的会话。`MESSAGE` 是原生 Rust 问题的数字编号。受管 scope 可用 `--owner-token` 或控制器环境中的当前凭据。用 `wfc status --dispatch ID` 查看回复及其诊断。回复明确未送时可重试。输入可能已送达时，账本会保留回复占用，后续调用会拒绝再次发送。

Herdr 公开回复要求先从原 pane 核实当前宿主的聊天输入框可写且为空。可识别的布局包括 Codex、OpenCode 默认会话输入框和 Claude Code 经典输入栏。已有草稿或无法核实的布局会给出明确未送的诊断。

bundled 回复适用于当前 Codex 会话中可识别的输入框。先在原票据的主屏确认空框，粘贴后核对完整单行草稿，再发送一次 Enter。两次读屏都确认输入框恢复为空才记为已接受。

`--launch-config` 优先于 `WFC_LAUNCH_CONFIG`。启动参数依次为宿主的 `runtime` 数组、`command` 数组、wfc 为本次任务生成的 Codex 参数。路径含空格时直接写在同一个 JSON 字符串中。例如 npm 安装的 Codex 可以指定 Node 和脚本各自的绝对路径。

```json
{
  "hosts": {
    "codex": {
      "runtime": ["/opt/Node bin/node"],
      "command": ["/opt/Codex CLI/bin/codex.js"],
      "env": {"CODEX_HOME": "/srv/worker profile"}
    }
  }
}
```

使用原生 Codex 可执行文件时，在 `command` 中填入该文件并省略 `runtime`。worker 先继承调用进程的环境，再依次叠加顶层 `env`、宿主 `env` 和 wfc 的本轮身份、状态及报告路径。wfc 会过滤继承环境和启动配置中的 `WFC_CONTROLLER_TOKEN`、`WFC_OWNER_TOKEN` 和旧 `WFC_WORKER_CALLBACK`（名称不区分大小写）。专用 worker 回调由调度层提供。Codex 默认以 `workspace-write` 和 `never` 审批策略启动。

#### Linux 受管工位

已授权的总控可将 `WFC_WORKSTATION_CONFIG` 指向分配根目录下的 `.wfc-policy.json`，再用 `wfc dispatch --host codex --backend bundled --scope S --role R --task FILE --cwd DIR --report FILE` 派工。分配根首次使用时写入控制域绑定，后续使用同一个控制器状态目录。先按现有 owner 流程管理 scope，再使用当前凭据派工。

```json
{
  "controllerState": "/srv/project-router/state",
  "allocationRoot": "/srv/project-workers",
  "seats": [
    {
      "id": "ticket-77-review",
      "scope": "project",
      "role": "review",
      "access": "review",
      "cwd": "/srv/project-workers/ticket-77-review/candidate",
      "tasks": "/srv/project-workers/ticket-77-review/tasks",
      "reports": "/srv/project-workers/ticket-77-review/reports",
      "runtime": "/srv/project-workers/ticket-77-review/runtime",
      "codex": "/srv/worker-tools/codex",
      "candidateSha256": "REPLACE_WITH_FROZEN_CANDIDATE_SHA256",
      "expiresAt": 1800000000
    }
  ]
}
```

`expiresAt` 是 Unix 秒。由总控创建控制状态、分配根及各工位目录，使用真实绝对路径，禁止其他用户写入。四个工位目录须直接位于该工位 ID 的子目录下。任务与报告文件分别直接放在 `tasks` 和 `reports` 下。把已冻结的独审候选复制到 `cwd`，用 `wfc --workstation-candidate-hash DIR` 生成内容校验值。实施工位用 `implement`，省略 `candidateSha256`。链接工作树可配置同项目共享 Git 元数据目录 `gitRead`，该目录和工作树的 Git 指针均只读。代码提交及工作树创建由已获授权的外层入口执行。实施工位固定并单独只读挂载原 `.git` 对象，独审的 `.git` 指针留在已冻结的只读候选中。

受管工位需要支持 `openat2` 的 Linux 内核及运行策略、支持描述符挂载的 `/usr/bin/bwrap`、Linux 用户、PID、IPC 和网络命名空间，以及现成的用户 systemd 服务和实际 cgroup v2 委派，或显式提供的已委派 cgroup。工位的 `modelAccess` 为 `isolated-no-egress`，宿主网络与宿主本地服务不进入工位。当前 CLI 支持无出口的工位。原生在线模型会话需要已获授权的独立出口接入与工位私有认证，属于待验的部署能力。工位的私有 Codex 配置位于 `runtime/codex`。在已有卷的挂载点下创建普通分配目录和工位目录。分配根、工位 ID 目录、工位的四个授权根及共享 Git 目录本身不能作为独立或嵌套挂载。挂载点可以位于分配根上级。授予工位的系统路径保持只读。控制器私有状态及其挂载别名必须位于系统挂载和工位分配根之外。挂载检查逐级遍历，最多深入 64 层，宽目录与用户服务沿用同一文件描述符限额。

当前部署由同一个 `controllerState` 管理各已授权分配根。配置者须按底层卷路径检查分配根彼此独立，并与控制器私有目录互不交叠。绑定挂载别名按同一底层路径计。多个控制域的部署需要受信的统一分配入口核验各域的控制目录和分配根。宿主挂载由可信管理员管理，并在核验、启动和运行期间保持稳定。每次核验读取一份有界挂载表，通过已打开描述符的 mount ID 核对系统目录、共享 Git 和工位分配根。宿主的 bubblewrap、控制器 WFC 和策略指定的 Codex 可执行文件须来自可信的工具位置，底层路径位于工位分配根和控制器私有状态之外。启动使用已核对的工具描述符。发布时在锁内复核当前占用。旧工位目录缺失时须核对原执行组已清空的签名证据，才能批准底层路径互不交叠的新工位。

原始派工参数重复提交时沿用原派工号。已核实分配与请求的首派或重放回执包含顶层 `result`，结果为 `accepted` 时退出 0，其余启动结果退出非零。命令参数、所有者或占用记录在核验阶段即失败时，错误文本可直接写到 stderr。重放标记 `duplicate: true`，展示原启动及其会话字段。旧回执缺少原会话时省略 `hostSession`。后端启动意图前的中断可按原号和原任务内容恢复，控制器也可 `close` 并退役经证明尚未提交的 reservation。已退役派工保留原号和终态。启动意图已经登记时，读取原票据的签名证据。阶段标明挂载就绪、总控授权、实际进入 Codex 或已证实未执行，缺证据则保持 `uncertain`，启动回执的 `worker.state` 为 `unknown`。挂载检查拒绝时，控制器可在原启动票据中查看阶段和可用的数字 errno。续派、恢复和输入提交重新核对原工位。已运行的工位若到期、被撤回或 owner 换代，会由原执行组清理。已证实未执行且已确认清理时，可按原号 `close` 并记录工位释放。恢复也可凭原执行和替换票据的签名证据将替换轮次结算为 `definitely-not-sent`，同号重放沿用该结算。

工位内用 `"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT"` 回报。原收件箱生成可重放的数字回执。在 `wait` 和 `status` 的回执中，`reportSnapshot` 提供受控报告副本、SHA-256 和大小，读取报告时使用该副本。它也属于 scoped 回执的 canonical 正文。ACK 沿用原数值或稳定消息号，正文沿用排序、分隔符保留空格的 UTF-8 JSON。

受管工位的回调只接收本轮 `done` 和 `ask`。派发受管工位需要控制器对目标 scope 的有效授权及获准的启动能力。若部署要让工位提交结构化派工请求，还需配置能验证请求来源和目标绑定的可信宿主入口。

回执包含 dispatch、round、attempt、host、backend、scope、role、label 和报告绝对路径。省略 scope 会分配新值。默认 role 来自报告目录名最后一个连字符后的部分。Codex 的 git/network 开关作用于宿主参数，OpenCode 和 Claude 的回执会说明这些开关的处理结果。

点名查询 `wfc status --dispatch ID` 返回当前 worker 状态、各轮任务结果及消息。首条完成回报固定该轮的报告和 Git 快照。后续领取或进程退出仍能查回原结果。

`dispatch` 接收调用方指定的角色、任务文件和工作目录。`--` 后依次放受控 worker 的程序和参数。下面的 Bash 示例让 worker 在工作目录中写出它实际读到的任务，再由另一个 CLI 查回编号。

```sh
export WFC_STATE="$(mktemp -d)"
work="$(mktemp -d)"
printf '检查发布说明\n' > "$work/task.md"
wfc dispatch --role reviewer --task "$work/task.md" --cwd "$work" -- \
  python3 -c 'import os, pathlib; pathlib.Path("received.md").write_bytes(pathlib.Path(os.environ["WFC_TASK"]).read_bytes())'
wfc status
# 将 ID 换成 dispatch 输出中的 d-… 值
wfc status --dispatch ID
```

任务文件、工作目录和显式指定的程序路径都可以相对于调用方。程序也可使用 PATH 中的命令名。worker 以指定目录为当前目录，从 `WFC_TASK` 取得任务文件的绝对路径，并从 `WFC_REPORT`、`WFC_SCOPE`、`WFC_ROLE`、`WFC_DISPATCH`、`WFC_ROUND`、`WFC_ATTEMPT` 和 `WFC_STATE` 取得本次派发上下文。任务文件和工作目录的绝对路径需能用 UTF-8 表示。CLI 在标准输出返回一行 JSON，含 `dispatch`、`round`（首次为 1）、`attempt`、`role`、`task` 和 `cwd`。`status` 的 `dispatches` 数组列出已交付记录，可用 `--dispatch` 按编号查询。启动失败或查询未知编号时，CLI 返回非零退出码并打印诊断。

在 Linux 上，受控入口用同一个 `wfc` 启动独立会话。worker 成功启动且记录可查后，派发命令即返回，终端可以关闭。worker 的三个标准流连接到空设备，需要保留的输出应写入文件。使用 `wfc status --dispatch ID` 查询本次进程的结果。回执中的 `worker.state` 初始为 `running`，任务进程树退出后变为 `exited`，附带根进程的 `exit_code` 或 `signal`。例如 worker 退出 7 时，派发回执仍有效，稍后可查到 `exit_code: 7`。

`wfc close ID` 通知该任务的后台进程回收其 worker 和后代。后台进程只向自己尚未回收的子进程发送信号。成功回执含 `operation`、`result`、`dispatch`、`round` 和 `attempt`。重复调用安全，已结束的任务保留原退出结果。根进程被本次关闭终止时，`worker.state` 为 `cancelled`。回收超过 5 秒会返回非零，可再次用同一编号查询或关闭。若后台进程意外退出且未留下结果，状态为 `unknown`，close 会报告无法确认。本版 Linux 实现使用本机状态目录上的文件锁和可读的 procfs 子进程列表。

其他平台沿用前台派发，等待 worker 成功退出后发布记录。worker 的标准错误沿用调用方的标准错误。

派发时用 `--report FILE` 绑定本轮报告路径。相对路径从派发命令所在目录解析，省略时使用 worker 工作目录下的 `report-<dispatch>.md`，每次派发各有一个文件。用 `--scope NAME` 把多项派发分到同一个总控组，省略时会生成独立的组名。worker 从 `WFC_REPORT` 和 `WFC_SCOPE` 读取这两项。报告父目录会在启动前创建。

```sh
# worker 写好报告后提交，可用同一条命令安全重试
wfc done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT"
# worker 需要总控决定时发问
wfc ask "先检查哪项？" --options "构建,测试" --attempt "$WFC_ATTEMPT"
# 总控领取派发到 team-a 的消息
wfc wait --scope team-a --timeout 30
```

`done` 核对 `WFC_DISPATCH`、已提供的轮次和 attempt，以及已写好的报告文件。提交其他文件会退出 1。首次提交记录派发工作目录的 Git 提交号 `head` 和有无未提交变更的 `dirty`（含未跟踪文件）。目录不在 Git 仓库中、Git 失败或单条命令超过 5 秒时，两项均为 null。

显式传入 `--attempt ID` 时，默认重试键为 `done:<dispatch>:<attempt>`；也可自定 `--message-id KEY`。同一派发、同一键与相同报告重试，返回原数字编号 `message` 和稳定编号 `messageId`，标记 `duplicate: true`，保留该消息首次采集的 Git 快照。不同键分别创建消息。旧式调用可只设置 `WFC_DISPATCH`，新派发同时省略两个选项时，每次调用各产生一条消息。升级前尚无报告绑定和 scope 的 R1 派发，worker 保留原启动环境并重试原命令时，会取回原编号和领取状态。跨轮复用报告路径或轮次历史不全时，应传入本轮的 `--attempt`。

`ask` 把问题交给派发所属的总控组。`--options` 按逗号拆分并去掉空项，省略时为空列表。显式提供 `--attempt` 时，相同问题和选项重试会取回原编号。也可用 `--message-id` 自定键，同一派发内用同一键提交不同内容会报冲突。任务存活并等待答复时，状态显示 `asking` 和 `waiting-human`。

在 Linux 可用 `wfc nudge DISPATCH --text TEXT [--message-id KEY]` 提醒当前仍在处理任务的 Codex worker，适用于 bundled。bundled 在原终端的空输入框发送单行提醒。滚屏后仍能核对原对话末尾及紧接其后的完整新用户消息时，才发放回执。省略 `--message-id` 时，每次合法调用都是一条新提醒，可以主动再次发送同文。需要在返回丢失或结算报错后精确取回回执时，从首次发送起为该意图使用同一个键。同一派发内，同键同正文会取回原数字 `message`，同键不同正文会报冲突。发送结果仍待核对时，只有匹配且已证实送达的收据可以用于补结算。另一条输入待核对时，已有的确认键仍可只读取回原号，新输入会继续受阻。

已完成的 bundled Codex worker 仍在线时，可用 `wfc continue DISPATCH --task FILE --report FILE` 给原终端下一项任务。原运行票据与历史回报保留，新一轮使用新的 attempt 和回调引用。新报告须用原报告目录中的新路径。原输入框须为空，且画面能完整核对本次指令。相同任务和报告路径重取本轮回执，待核输入不会重发。

bundled Codex 的草稿跨越视觉行时，WFC 会短暂加宽视口以核对单行草稿。写入前的重绘若被运行时证实拦下了 Enter，当前请求会再次核对同一草稿，并在有限次数内继续。旧运行时缺少画面保护能力，或正文超过可核验的宽度或 Codex 预览上限时，命令在粘贴前终止。已证实送达的输入仍保留回执。若恢复尺寸时失权或无法确认恢复，命令和 `status --dispatch ID` 会在 `viewportRestore` 显示恢复结果。

bundled Codex 提醒或续派若能证实首帧未向终端写入字节、账本暂时无法结算，且原待核记录仍完整，错误会附带 `noSendProof`。恢复合法写权限后，当前 owner 可用原参数加 `--no-send-proof PROOF`，把原审计结算为 `definitely-not-sent`。这一步只结算记录。缺少证明、执行身份变化、账本已有对应正文或新轮回调时，原输入继续待核。

bundled Codex 的 `continue`、`nudge` 和 `reply` 若可能已粘贴、且能确认本次 Enter 未写入终端，会报告 `enter-not-sent`。`status --dispatch ID` 在续派或提醒的 `audit[].inputResult`、或回复的 `messages[].category` 中显示该结果。续派和提醒的 `draftResult: "may-remain"` 表示输入框可能仍有草稿。若 Enter 可能已写入、但提交无法确认，命令报告 `uncertain`。

旧提醒仍待核时，即使本轮的完成回报已标记为 `processed`，`continue` 也会停在写入前。两个 Codex 线程可以显示相同的历史和空输入框，原日志仍打开也无法确认当前输入框属于哪个线程。人工核对时，从 `wfc status --dispatch ID` 找到原轮次、回报、ACK 和提醒审计。如果能独立确认原会话 ID，再查看该会话的实际对话和草稿。若为 `enter-not-sent`，核对并处理可能残留的草稿。若为 `uncertain`，先确认原提醒是否已提交，并保留核对证据。手动清空草稿后，WFC 仍保留原输入为待核。

需要推进下一项任务时，可按现有流程用 `wfc dispatch` 新建派工，使用新任务和新报告路径，并在任务简报中引用原派工号、回报和人工核对结果。原派工及其报告、ACK 和输入审计仍可查询。当前轮已接受的续派可用原参数取回原回执，审计中的 `recoversDraft` 保留其关联的原提醒。

旧同文或旧拒收从滚动历史重现时，画面可能和一次实际新输入相同。此时命令会保留待核，`wfc status --dispatch ID` 的 `audit` 可以查看原轮次及诊断，重试不会再发键。若续派的 worker 已用该轮的 `--callback-ref` 成功发问或回报，可以用原 `continue` 参数重取同一输入的回执。

首轮仍在执行的 bundled Codex 普通任务，可用 `wfc handoff DISPATCH --host opencode --backend bundled` 交给新的 bundled OpenCode worker。交接沿用原 scope、任务和报告路径，并为目标生成新的 attempt。只有签名回执确认原票据的完整执行组已经关闭，才创建目标。同一请求重取原审计和确认票据，待核请求可用 `wfc status --dispatch ID` 查看。已完结任务的下一轮交接仍待接入。

旧输入及交接回执仍可用 `wfc status --dispatch ID` 查看。

在已认领的组中，worker 可用启动时分配的独立回调凭据发问或回报。总控兼容入口使用当前租约的凭据。`ask` 与 `done` 均接受显式的 `--owner-token`。

`wait` 默认等待 3600 秒，`--timeout` 接受小数秒，设为 0 可立即查询。它按提交顺序返回 `messages`，包含派发、轮次、attempt、角色、scope、数字编号 `id` 和 `messageId`。报告消息包含路径和 Git 快照，问题消息包含 `question` 和 `options`。可按 `--scope NAME`、`--dispatch ID` 或两者共同筛选。首次提交为 `unsent`（版本 1），领取为 `received`（版本 2）。消息在输出前标记为已收取，其他等待者可领取剩余消息。超时返回 `{"messages":[],"timedOut":true}`，退出码为 3。

Linux bundled Codex worker 的运行中观察使用同一收件箱。可归属的 Codex 终态错误记录为 `host_error`，明确额度耗尽的 `fault.category` 为 `quota`。普通终态 429 保留其错误码和 HTTP 状态。终态须对应本轮已验证的 Codex 回合起点。启动一次重试本身不会结束已有故障，恢复需要同一 rollout 的实质进展或成功终态。暂时读不到运行时的情况仍使用现有的未知状态。监测到已上报的故障后有新活动时，`runtime_recovered` 回执记录恢复证据。

`status` 以只读方式显示当前 `runtimeObservation`，`wait` 和 `relay` 发布回执。每个 worker 的只读查询从已校验的游标继续，最多查阅 8 MiB 新日志。候选证据超出读取范围或单条记录超过 4 MiB 后尚未找到可信回合起点时，查询可显示 `runtime_evidence_incomplete`。证据只包含结构化错误类型、时间和执行标识。已发回执按逻辑轮次和物理执行去重，重启后仍可按原号查询和确认。轮次时限用 `WFC_MAX_TURN_SECONDS` 设置，默认 3600 秒。已接受的回复或 nudge 会更新时限起点。没有近期日志进展的在途 Codex 回合可按 `WFC_ACTIVITY_AFTER` 或 relay 的 `--stall-after` 报告，默认 300 秒。对应阈值设为 0 会关闭该计时。等待 `wfc ask` 的回复期间保持原有等待状态。

总控重启后，运行 `wfc status --dispatch ID`，从 `dispatches[0].messages` 找回原消息。历史按提交顺序排列，查询不会改变回执。处理完报告后，用消息的数字编号或稳定编号运行 `wfc ack MESSAGE`。回执变为 `processed`，版本增加一次。并发确认时只有一个调用实际推进状态，其余调用和稍后的重试返回同一版本，并标记 `duplicate: true`。

用 `wfc owner acquire --scope team-a --owner controller-a` 为该组认领默认 60 秒的租约。将返回的 `token` 保存在总控环境的 `WFC_CONTROLLER_TOKEN` 中，或在单次操作时用 `--owner-token` 指定。用 `wfc owner renew --scope team-a` 续租。另一位总控可用 `wfc owner takeover --scope team-a` 接管并领取新凭据。接管完成后，旧凭据的 `wait`、`ack` 和下一批 `relay` 会报 `stale_controller_owner`。

状态目录一旦有租约记录，`wait` 和 `relay` 都需要指定 `--scope`。尚未认领的组仍可用原命令。普通总控可用 `status --dispatch ID` 查看组的 owner、代数和租约状态。

Herdr 的布局启动请求一旦有字节写出，私有启动描述就留给同次监督进程读取并删除。结果失联时，复取原审计也不会再次提交。一直无人接管的描述须等该次启动已证实无法执行后，才可从私有状态目录回收。

Herdr 首轮 Codex 离线恢复可用 `wfc resume DISPATCH`，沿用原任务和报告。恢复核对原服务、窗格、已记录的写者和退出回执。带全树监督的执行须有同一次启动的整树停止回执。早期执行沿用原窗格和已记录写者的离线证明。

外部投递结果为 `unknown` 时，先核实对方确已收到，再用下面的命令记录证据。

```sh
wfc resolve MESSAGE --actor reviewer --reason "核对外部送达记录" \
  --evidence "外部回执编号" --body-hash SHA256
```

`--source` 默认为 `operator`。成功裁决后状态为 `received`，之后仍可单独 `ack`。同一声明可重试，改动证据或哈希会报冲突。`--body-hash` 是消息正文的 SHA-256。当前完成消息的正文字段为 `attempt`、`report`、`role`、`round`，带 `scope`、`head`、`dirty` 的快照还要保留这些字段及其原值。受管工位回执须保留完整的 `reportSnapshot` 对象，包含原始 `path`、`sha256` 和 `bytes`。按键排序，以 UTF-8 编码 JSON，在冒号和逗号后各留一个空格，相当于 Python 的 `json.dumps(body, ensure_ascii=False, sort_keys=True).encode("utf-8")`。如需确认处理的是同一份正文，`ack --body BODY` 接受这段 JSON 原文。

本版首次领取缺少正文哈希的旧消息时，会将实际交付正文的 SHA-256 和 `received` 状态一起保存。升级前已领取的旧消息可能在后来写入收件箱时被补上两个值为 null 的 Git 字段。同一派发、同一 attempt 的第一条记录若带有请求键，缺少创建时间、显式 scope 和正文哈希，且两个 Git 字段均为 null，`ack --body` 也接受旧版领取时的四字段原文。判断时还会查看整份收件箱中排在它之前的记录。旧程序追加回报时需要读写整个收件箱；较早记录中的空请求键会使它读取失败，而保留至今的显式 scope、非空 Git 快照或创建时间也能排除旧程序曾在其后写入。其他派发的普通旧记录可以排在它前面。

提供正文的 `ack --body` 和提供摘要的 `resolve --body-hash` 都核对当前记录的正文；若记录已有正文哈希，还会核对已存哈希。省略正文的 `ack MESSAGE` 按消息编号和交付状态确认。在 Unix 上，确认或裁决因目录同步失败而报错时，可重试同一命令。重试会补做同步，并保留已有版本与裁决证据。

Rust 默认使用用户主目录下的 `.local/state/agent-router`，可用 `WFC_STATE` 指定独立状态目录。帮助、版本和内核入口都不会读写调度状态。与 Python 版并排使用时，把两份 `wfc` 放在不同目录，分别使用显式路径，并为每次调用指定各自的 `WFC_STATE`。

### 在 Linux 预览和回收 worker

```sh
wfc reclaim
wfc reclaim --yes
wfc reclaim --dispatch ID --dispatch OTHER_ID --yes
```

默认预览只列出任务已完成且资源仍在的原生派工。可重复使用 `--dispatch` 点名，包含未完成任务。命令会合并重复编号，并在开始回收前检查所有点名编号。预览只读取状态。加 `--yes` 后，命令会逐项在 scope 锁内复核当前执行、任务状态、资源归属和授权，确认账本可以发布回收记录后，再使用 `close` 的核验逻辑回收资源。受管理的 scope 使用 `--owner-token` 或现有的控制者令牌环境变量。

回收通常在标准输出返回每项结果。已消失或执行已变更的项会跳过。拒绝、失败或证据未决的项也有标准错误诊断，并使退出码为 1。中途失去授权时，命令以授权错误结束，之前成功的回收仍可通过 `status --dispatch ID` 核对。只有确认关闭的执行才会记录 `reclaimed`，完成回报、报告文件、工作目录和相邻会话会保留。

### 在 Linux 查看 Python 历史

```sh
WFC_STATE=/path/to/copied-state wfc status
WFC_STATE=/path/to/copied-state wfc status --dispatch ID
WFC_STATE=/path/to/copied-state wfc reclaim --dispatch ID
```

Linux 的 `status` 优先使用原 Rust 目录中的派工、消息账本或仍持有注册锁的 relay。只留空目录时，命令按 Python 规则查找 `router.db` 并显示旧库历史。可通过绝对路径选择独立的旧库副本。两种记录共处一处时，`wfc-legacy-state status` 可直接查看 SQLite 历史。

通过编号查询原生派工时，目录可遍历且该记录可读即可。列表查询缺少目录读取权限时会报告错误。发现旧库时，若原生 `messages.json` 路径指向目录等非普通文件，`status` 会报告路径类型错误。

Python 状态目录在 `WFC_STATE` 缺省或为空字符串时为 `~/.local/state/workflow-core`，字面值 `~/custom` 按用户主目录展开。空字符串让 Linux `status` 直接选择 Python 目录。缺省或非空设置在两处都没有记录时，`status` 返回原 Rust 路径的空视图。带账号的路径无法展开时，`status` 保留原 Rust 字面路径。选中旧目录时，循环链接等文件系统错误会显示诊断。`reclaim` 优先使用原生记录，选中旧库时提供只读预览。旧库的会话存活情况显示为未知。原生消息账本的路径查询失败时，可读的旧库仍可用于预览。`status` 和 `reclaim --yes` 继续报告路径错误。旧 schema 缺项会提示，WAL 模式需先用 SQLite 导出私有副本再查看。

Linux 组合验证可用 `python3 -B tests/legacy_public.py target/release/wfc`。停写、核对原回执、后端查证和副本还原见 [Python 状态组件](crates/legacy-state/README.md)。

启动 `wfc --kernel` 会收到一行 JSON 握手，其中含协议版本 1 和本次启动的 generation。保持标准输入打开，每行发送一个 JSON 请求。spawn 返回 nonce，后续 read、input、resize 和 close 使用同一个 unit、generation 和 nonce。关闭标准输入会结束内核。smoke 启动真实子进程，等待它就绪，调整窗口，输入随机文本并核对它回写的反转文本。

WFC 的 `build.py --bundled-kernel <内核文件> --kernel-notices <许可证目录>` 接收以上两项输出，将内核放在 WFC 旁边，命名为 `wfc-kernel` 或 `wfc-kernel.exe`。这份同名兼容副本支持 Python 的无参数内核调用。运行时也可将 `WFC_BUNDLED_KERNEL` 指向该副本。Windows 默认使用系统 ConPTY（Windows 的伪终端接口）。

旧安装若已将 `WFC_BUNDLED_KERNEL` 指向 `herdr-kernel-prototype`（Windows 为 `herdr-kernel-prototype.exe`），可保留原路径和文件名，用新产物替换该文件。Python 会以无参数方式启动它并读取握手。若原来使用其他自定义文件名，把新产物复制为 `wfc-kernel`（Windows 为 `wfc-kernel.exe`），将 `WFC_BUNDLED_KERNEL` 设为这份副本的绝对路径。能传入启动参数的调用方也可保留自定义文件名，显式传入 `--kernel`。

**可选的 Microsoft ConPTY 包**需要四个运行时文件。先按清单校验 nupkg 和三个二进制文件的 SHA-256，再按各自的 destination 放到内核可执行文件旁的 `conpty/` 目录内。按 notices 中的 destination 把两份署名放到同级 `THIRD-PARTY-NOTICES/`。第四个运行时文件是 `conpty/herdr-conpty.json`，与 `conpty.dll` 同目录。[Microsoft 包清单](packaging/windows/conpty.json)

从本仓根目录运行下面的命令，将最后一个参数换成内核可执行文件所在目录。它从同一份包清单生成标记文件，字节格式与 Herdr 的 `marker_data` 一致。[固定版本的生成逻辑](https://github.com/herdrdev/herdr/blob/ee5bfb5041bb3e4a49d591c72308aae3c81ecdde/scripts/package_windows_conpty.py#L237-L248)

```powershell
@'
import json, sys
from pathlib import Path
m = json.loads(Path("packaging/windows/conpty.json").read_bytes())
files = m["bundles"]["x86_64"]["files"]
marker = dict(schema_version=1, package=m["package"]["id"], version=m["package"]["version"],
              architecture="x86_64", files={f["destination"]: f["sha256"] for f in files})
(Path(sys.argv[1]) / "conpty/herdr-conpty.json").write_bytes(
    (json.dumps(marker, indent=2, sort_keys=True) + "\n").encode("utf-8"))
'@ | python - "C:\path\to\kernel-directory"
```

Unix 内核关闭仍存活的子进程时检查并终止其进程组。Windows 内核关闭直接子进程。WFC 负责整棵执行树，包括根进程先退出、后代另建会话、运行时意外退出，Linux 使用委派的 cgroup v2，Windows 使用 Job Object。普通终端往返可单独运行。验证整棵树时，另备 WFC 提交 `3c06c0905faaf9e61de49404c33e70720409607f` 的干净测试树。Linux 先将 `WFC_BUNDLED_CGROUP_ROOT` 指向测试专属且可写的委派目录，再运行下列命令。Windows 在原生 PowerShell 中用 python 运行同一脚本，传入 .exe。

```sh
cp target/x86_64-unknown-linux-gnu/release/wfc target/wfc-kernel
timeout 240s python3 tools/check_wfc.py /path/to/workflow-core target/wfc-kernel
```

脚本运行 WFC 已有的六个真实进程用例，并检查每个用例都实际执行。首次候选的 Linux x64 独立编译、终端测试和 stdio 往返已实测。Windows 原生和 Linux 委派进程树的验收由总控在冻结候选上执行。[来源、补丁与复建方法](SOURCES.md)

## 将完成回执送回控制端聊天

在发起派发的 Codex 会话内，使用同一份 `WFC_STATE` 和派发回执中的 scope 注册 relay。例如，下面的转发进程独立运行 90 秒，启动命令返回它的 PID 和日志路径。

```sh
wfc relay --codex --scope review --for 90 --detach
wfc status
```

`status.waiters` 显示正在运行的 relay、scope 和目标线程。也可以用 `--codex-thread UUID` 指定线程。wfc 在 Codex 的 sessions 目录读取该 UUID 的会话记录，验证它属于顶层聊天；有 `CODEX_THREAD_ID` 时还会与当前会话核对。省略 `--for` 或设为 0 时持续运行。无人认领的 scope 可直接使用。省略 scope 时，当前状态目录内的 scope 须全部无人认领，relay 才会领取各 scope 的回执。

Linux 和 Windows 默认通过本地控制套接字上的 WebSocket 连接已持有原线程的共享 Codex app-server。默认连接 `CODEX_HOME/app-server-control/app-server-control.sock`。若聊天通过 `codex --remote unix://PATH` 连接专用 app-server，请传入同一绝对路径 `--codex-socket PATH`。接入默认共享服务的聊天可以使用 `codex --remote unix://`。relay 核对 Codex home、线程 UUID、会话记录路径及加载状态。Codex 0.172.0 的私有进程内宿主没有外部控制入口。原线程必须由可访问的共享服务持有，直投才可使用。初次连接失败或目标未加载时，原号保持可由 `wait` 领取。

Windows 直投要求套接字目录由当前账户拥有，且目录的受保护访问控制列表只授权该账户。relay 在握手前通过 Winsock 查询连接对端的进程并核对账户和提权状态。默认路径要求两端均未提权。显式路径要求两端属于同一账户并具有相同提权状态。如果系统无法证明端点归属，直投将拒绝提交，尚未发送的原号仍可由 `wait` 领取。

Windows 直投在原线程忙时保留待发消息，空闲后用 `turn/start` 开启一轮。Windows 队列模式先看原生回合记录，旧版本没有回合证据时由 Codex 队列安排。一次只合并同一 scope 内、能装进一次提交的待发消息。Linux 仍可用 `turn/steer` 向当前轮交付。直投读回之后回执变为 `received`。聊天按原 `messageId` 执行 `wfc ack MESSAGE` 后变为 `processed`。收到「等待读回」的 ACK 诊断时，可在账本显示 `received` 后重试同一个原号。可确认的未提交使原号恢复为 `unsent`。

无法确认的投递保留为 `unknown`。账本保留原 scope、目标、通道、批次和认领版本。同一 scope 向同一 Codex 线程发送前须先核对原目标，重启、换 owner 和换用 `--queue` 都遵循这一顺序。不同 scope 或目标的直投可独立推进。仅观察到原线程历史中的完整原文，或观察到显式队列中的同一提交，才可自动确认。需要人工处置时，依据原目标证据使用 `resolve`。确认未提交时，在原 relay 停止后用 `wfc resolve MESSAGE --outcome unsent --claim-version VERSION`，并提供原正文哈希和证据。VERSION 取自核对时未知回执的 `statusVersion`。再次认领会保留 `messageId` 并分配新版本，需要为新版本单独核对证据。早期账本的未知回执可能缺少目标记录，该 scope 需人工核对。单次调用按 `WFC_QUEUE_TIMEOUT`（默认 60 秒）或 relay 的剩余寿命中较短者设置期限。

指定 `--queue` 后，relay 使用 `codex queue --thread … --message … --resume`。忙碌的 Codex 聊天会等到后续轮次再处理队列。队列确认即记为 `received`，聊天仍需按原号确认 `processed`。队列程序启动失败会恢复为 `unsent`，下次轮询可重试。队列明确报告找不到目标时恢复为 `unsent` 并退出。超时或其他不明结果保留 `unknown`。

在 Linux，每次队列调用都有独立的进程组。队列程序和继承该组的临时辅助进程由同一监督进程清理。队列返回、调用超时、relay 意外退出都会触发清理。已有 Desktop 服务保有自己的进程组。需要在调用结束后继续运行的宿主，应在独立会话或进程组中启动。

Linux 也支持 OpenCode 控制端，使用正在监听的 OpenCode TUI 或 `opencode serve` 的 HTTP(S) 地址和原会话 ID。

```sh
wfc relay --opencode-url http://127.0.0.1:4096 --opencode-session ses_example --scope review --for 90 --detach
```

`--opencode-url` 可带路径前缀。省略端口时使用 HTTP(S) 默认端口，显式端口用 `1` 到 `65535` 的十进制数字。IPv6 地址用方括号，例如 `http://[::1]:4096`。区域标识沿用 libcurl 的地址解析规则，例如 `[fe80::1%25eth0]` 和 `[fe80::1%eth0]`。CLI 在 relay 注册和领取回执前校验括号内的 IPv6 和显式端口。普通主机名和 IPv4 沿用原有地址解析规则。

两个 OpenCode 参数必须成对提供，与 Codex 目标互斥。`status.waiters` 显示 OpenCode 的目标 `session`。relay 向该地址的 `/session/<id>/prompt_async` POST 一批原回执；聊天仍用原 `messageId` 确认。HTTP 2xx 确认为 `received`，明确拒连则恢复为 `unsent`。重定向、其他 HTTP 状态、超时和连接中断均保留 `unknown`。relay 直连显式目标，使用系统 TLS 信任库，按 `WFC_QUEUE_TIMEOUT`（默认 60 秒）或剩余寿命中较短者设置请求超时。Linux 可执行文件链接系统 OpenSSL，HTTPS 验证使用系统信任库。
