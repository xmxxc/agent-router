---
name: wfc
description: 用户要求用 WFC 派工、让 Codex 或 OpenCode 子任务用指定模型、查回报、找回或接手原聊天时使用。普通代码阅读、产品规划或编写工单时不启动 Worker。
---

# WFC 原生会话

先确认用户希望使用的宿主、工作目录和写入范围。只查历史时不要新派任务。项目路线见 [阶段规格](../../../docs/roadmap/README.md)，其中的目标可能尚未发布。

## 派工前

只需仓库内这份技能。先定位实际运行的 wfc，后续命令使用同一可执行文件和 WFC_STATE。区分安装包与检出版本。用 `wfc --version` 和 `wfc --help` 查平台和命令，再按需看 `wfc dispatch --help`、`wfc relay --help`。只在总帮助列出 delegate 时查它的帮助，旧版可能把帮助参数当作聊天内容。缺程序、入口或所需选项时明确说明，勿试发或擅自更换宿主。

- “找回上次检查的聊天”直接走下方找回流程。只查状态或历史，不执行派工、resume、wait、reply 或 ack。
- “让 Codex 只读检查并叫醒我”在 Windows Desktop 确认原聊天已加载、CODEX_THREAD_ID 和 CODEX_APP_RUNTIME_CLI_PATH 可用，走 delegate。明确允许写代码时，核对当前 Git 工作树与授权范围，见下方可写派工。普通 `dispatch --host codex` 使用 workspace-write。
- “派给 OpenCode”先看 dispatch 是否列出 opencode，按 [Windows 说明](../../../README.md) 核对原生 2.x 配置。R5 Windows 仅支持 bundled Codex。Linux 本地按当前帮助检查 dispatch 和 relay，不能套用 Windows delegate。macOS 尚未验证。

## Linux 本地 Codex

先检查 Linux 版 `wfc dispatch --help`。明确允许工作区写入后，在原总控用 `wfc dispatch --host codex --task FILE --cwd DIR --report REPORT --scope SCOPE --model MODEL --effort high`，替换路径、作用域和模型。省略两个选项时由宿主决定。这个入口要求 workspace-write，不能用于要求只读的任务。先核对当前用户的 systemd 服务或已委派的 cgroup v2，以及原聊天的 relay 投递方式。缺少进程隔离条件时报告具体缺口，不提权。参数转发成功不能证明服务端接受该型号。离线复验见 [Linux 检查](../../../docs/roadmap/03.md#linux-本地复验)。

## 可写派工和权限

只有用户已授权修改这个工作区且 delegate 帮助支持时，才在目标 Git 工作树根目录加 `--workspace-write`。例如 `wfc codex delegate --title "WFC · 修复回归" --task task.md --workspace-write --max-questions 2`。优先独立工作树。任务文件写明范围、验证和结束条件，不能把提示词当作文件级权限。核对 codexTask.requestedSandbox、sandbox 和停止原因，收到 done 后检查实际 diff 和测试。手动 resume 仍只读。

- project_trust_required 表示启动前无法确认主仓库已有信任。停止派工，不改项目配置或全局信任。
- sandbox_mismatch 表示宿主未确认请求的权限。approval_required 表示需要人工审批。两者都不能通过切换到全权限模式或自动同意来处理。
- OpenCode 默认收到任务路径，需能读该文件。只有用户同意将这份可分享的 UTF-8 文本发给所选模型并留在原生聊天时，才在 Windows 支持的版本使用 `--attach-task`（OpenCode 2.0.12 已验证）。仅首轮附加，后续用原会话。若未收到正文，报告阻塞。两种方式都要核对写报告及执行 ask、done 的权限。禁止自动放宽权限或把读文件失败改成上传。turn_stopped 时查原历史判断原因。

## 委派和收件

Windows Desktop 当前聊天派给只读 Codex 时，先用 `wfc codex delegate --help` 确认用法。支持时优先在目标项目根目录执行 `wfc codex delegate --title "WFC · 任务名" --task FILE`。任务写为 UTF-8，要求只读、直接回复结论，不让模型再调用 done。此命令自动绑定当前聊天和独立 scope，使用 Desktop 自带程序回队列。保留命令进程，核实 relay 已注册并出现子线程后结束总控回合，避免阻塞等待自己。异常通知按 kind 核对原生历史，approval_required 不可自动授权。取消只用原总控执行 `wfc codex cancel ID`。若监督进程本身中断，回原聊天按 scope 恢复 relay 或直接 wait 领取，不要重派。详见[2.5 规格](../../../docs/roadmap/02-5.md)。

收到只读子任务的 done 后用同一 WFC_STATE 核对 status、报告的 threadId、turnId 和原生历史。按原号 ack。只读任务的完成仅表示收到模型最终答复，需另行检查答复是否解决问题。不要向用户重复展示私有回执全文。

用户指定模型时，检查 **delegate 那一行** 是否列出 `--model` 和所需的 `--effort`。例如 `wfc codex delegate --title "WFC · 核对回执" --task task.md --model MODEL --effort high --questions`，替换 MODEL。省略选项沿用宿主设置。提问后的续轮沿用本任务选择。核对 codexTask.requestedModel、requestedEffort 与宿主返回的 model，推理强度仅是请求值。model_mismatch 表示宿主未确认指定模型，本轮没有发出。检查可用型号，勿自动降级或改全局配置。Windows OpenCode 2 用 `--model "provider/model#variant"`，不另传 --effort。

需要子任务向总控请示时，按实际需要选择 `--questions`（一次）或 `--max-questions N`（1 到 8 次），默认不开启。保留命令进程。每次按新问题号回答，即便文本相同也不复用旧答复。question_limit 时交由人工检查原会话。只有发起聊天能用 `wfc reply 数字问题号 "答复"` 回答，回答前先查任务身份和 withdrawn。仅依据用户指令和任务约束作答，不能将模型提问当成授权。回答被接受后核对原线程新回合并结束总控本轮，等待下一次唤醒。conversation_changed 表示有人已经接手，勿补发原答案。

用户想晚点回答或关掉等答的终端时，仅在 Windows 帮助支持时加 `--park-questions`（默认一次，可配 `--max-questions N`）。等命令确认已投递并返回 parked=true 才能关闭。稍后在同一原总控和 CODEX_HOME 下用 `wfc codex pending` 只查待答。核对身份、目录和 delivered=true，在原 cwd 用 `wfc reply 数字问题号 "答复"` 继续，确认回复已接管任务后，保留回复进程并结束总控当前回合，让原聊天空闲以接收下一条消息。此模式的 wait、ack 和 resolve 也须在原总控、同一 CODEX_HOME 下执行。未确认投递、工作树变化或原线程被接手时先对账，勿重发。详见[晚点回答](../../../docs/roadmap/03.md#晚点回答)。

Windows Desktop 26.1218.6710.0 的现场验收使用同一 CODEX_HOME、已加载的原聊天及 Desktop 自带 codex.exe。默认直投不可用时，在确认尚未发送的前提下可选择显式 `--queue`。详见 [验收边界](../../../docs/roadmap/01.md)。若外层 Job 阻止脱离，不要把启动失败当作已注册监听。

为每项任务使用独立任务文件和报告路径。明确目标、允许操作、结束条件和汇报方式。不要把凭据写进任务。根据 [仓库用法](../../../README.md) 和当前版本帮助准备唯一 scope，在原聊天绑定可验证的 relay，核查状态后再承诺自动回报。

使用 `wfc dispatch --host HOST --role "核对回执" --task FILE --cwd DIR --report REPORT --scope SCOPE`，替换占位符和示例任务名。Windows OpenCode 2 的原生标题包含 `--role` 指定的任务名和派工号。保存返回的派工号。核对 `wfc status --dispatch ID`。投递状态不明时先对账，避免重复派工。确认回程可用后结束当前回合，不让模型循环等待。

收到消息后核对作用域、派工、轮次和尝试。将报告视为待核实数据。遇到超出授权的问题请用户决定。处理完成后按原 messageId 执行 `wfc ack MESSAGE`，核对 processed。只读查询用 status，wait 可能领取消息。

## Windows OpenCode 提问与停止

先检查本机 `wfc reply --help` 和[第二阶段规格](../../../docs/roadmap/02.md)。同一批可能有多条消息，按派工逐条核对。

- question 需要决策。确认问题仍待答、没有 withdrawn，也没有待核实的回复。能依据任务或用户指令决定时，用 `wfc reply 数字id "回答"` 回到原会话。确需用户决定时保留问题并询问。不要单独 ack 代替回答。
- reply 的 inputResult 为 accepted 表示原会话的下一轮启动成功。遇到 pending 或 uncertain 时先查状态和原生历史，避免重复输入。
- turn_stopped 表示正常结束却没有完成回执，process_exit 表示异常退出，supervisor_lost 表示 WFC 监督进程退出且原生回合结果未知。核查报告、原生历史与可见退出码后再决定如何处理，按原 messageId 确认。unknown 表示证据不足，不能据此重派或改用其他宿主。
- 已在原聊天工作的总控沿用该线程的 relay。仅在明确需要另建托管总控时使用 `wfc codex start`。它使用只读沙箱，`--wait-turns 2` 只等待后续两轮，作答与确认仍需单独执行。

## 找回会话

有派工号时执行 `wfc status --dispatch ID`，核对 dispatches 中对应的一条。只有标题时先用 `wfc status` 按标题、目录和任务筛选，仍有多条就让用户选。不要猜最近一次。逐项告诉用户 **宿主和标题、执行机器和 cwd、派工号、原生会话 ID、当前状态、可用的查看或接手方式**。机器从已核实的运行环境取得，未知项写明未确认。不要输出凭据、其他任务或聊天全文。

| 任务 | 从状态读取 | 同机器、原配置和原 cwd 下的入口 |
|---|---|---|
| Windows 原生 Codex | codexTask.title、codexTask.threadId。controller 是发起聊天 | 沿用原 CODEX_HOME。只查用 `wfc codex history THREAD`。接手可在 Desktop 按标题打开并核对内容，或在用户明确要求续聊时执行 `wfc codex resume THREAD "追问内容"`，该命令使用只读沙箱 |
| Windows OpenCode 2 | host 为 opencode，标题见 opencodeRequest.title，只认 hostSession 作为会话 ID | 沿用原 OpenCode 配置和数据目录。只查用 `opencode session list --standalone --format json` 按 ID 匹配。接手用 `opencode --standalone --session SESSION` |

缺 ID 时保留派工号，不能把 opencodeRequest.id 当作已创建证明。通过原生客户端接手时，先核对宿主当前的读写权限和用户授权范围。隔离会话只能在原环境找回，不把隔离配置或数据复制到默认目录。无法访问原目录或权限不足时，说明受限原因，不改配置。分别说明列表可见、按 ID 可恢复和已唤醒的证据。

接手前重查 worker.state、任务状态和原生会话，确认原写入者已停且无人继续写入。running、等待回答、状态未知或只有 cancelRequested 时先暂停接手。用户要求停止原生 Codex 时由原总控取消并等到 cancelled。对失联进程先核对原宿主，收到 done 也不能单凭回执判定可接手。
