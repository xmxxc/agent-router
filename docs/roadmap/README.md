# WFC 开发路线

从 [#100](https://github.com/xmxxc/agent-router/issues/100) 接手。Windows [单机现场验收](01.md)、[第二阶段回归](02.md)和 [Codex 原生派工与双向问答](02-5.md)已通过。第三阶段见[项目技能、接手与选模验证](03.md)。Linux 本地 CLI 已在 WSL2 和独立 Ubuntu 设备复验，见 [#115](https://github.com/xmxxc/agent-router/issues/115)。WSL2 还通过了[真实 Linux Codex 的本机派工和原会话续聊](03.md#linux-原生-codex-派工和续聊)。第四阶段已完成本机断线实验，跨机 SSH 仍暂停。开发分支、main 和安装包分别核对。

| 阶段 | 可观察的结果 | 工单 |
|---|---|---|
| [一 · 单机](01.md) | 在 Desktop 派工，回到 OpenCode 找到原聊天 | [#101](https://github.com/xmxxc/agent-router/issues/101) [#102](https://github.com/xmxxc/agent-router/issues/102) [#103](https://github.com/xmxxc/agent-router/issues/103) |
| [一阶段补充 · 1.5](01-5.md) | Windows 自动建 Codex 原生会话，定向唤醒、查历史和重启续聊 | 本地开发版，关联 #100 |
| [二 · 唤醒](02.md) | 提问能回答，停止有交代，重复事件不刷屏 | [#104](https://github.com/xmxxc/agent-router/issues/104) [#105](https://github.com/xmxxc/agent-router/issues/105) [#106](https://github.com/xmxxc/agent-router/issues/106) |
| [二阶段补充 · 2.5](02-5.md) | 一条命令派给 Codex，原聊天收件，侧栏可接手 | [#111](https://github.com/xmxxc/agent-router/issues/111) [#112](https://github.com/xmxxc/agent-router/issues/112) [#113](https://github.com/xmxxc/agent-router/issues/113) [#114](https://github.com/xmxxc/agent-router/issues/114) |
| [三 · 日常使用](03.md) | 用 Codex 与 OpenCode 验证接手、受控写入和多轮问答 | [#107](https://github.com/xmxxc/agent-router/issues/107) [#108](https://github.com/xmxxc/agent-router/issues/108) [#109](https://github.com/xmxxc/agent-router/issues/109) [#116](https://github.com/xmxxc/agent-router/issues/116) [#117](https://github.com/xmxxc/agent-router/issues/117) [#118](https://github.com/xmxxc/agent-router/issues/118) [#120](https://github.com/xmxxc/agent-router/issues/120) [#121](https://github.com/xmxxc/agent-router/issues/121) |
| [四 · SSH，跨机暂停](04.md) | [本机断线与原号确认实验](peer-ssh-lab.md)已通过。两台机器间的回程仍待验 | [#119](https://github.com/xmxxc/agent-router/issues/119) [#110](https://github.com/xmxxc/agent-router/issues/110) |

## 下次只有半小时

1. 在本仓执行 `gh issue view 100` 和 `gh issue list --label wfc-native --label ready-for-agent`。桌面测试另查 ready-for-human。
2. 读子票及评论，只复现一个失败或打通一个验收步骤。用 `git status -sb` 和 `wfc --version` 区分检出代码与安装包。
3. 在票中记录“本次验证、证据、下一步、仍未验证”，留下可复跑的命令。只有现场证据才算真实唤醒。

## 基线与资料

规格基于 [R5 预发布版](https://github.com/xmxxc/agent-router/releases/tag/v0.1.0-r5.1) 的 ea264aad。当前文档分支保留该代码。main 与安装包可能不同。[PR #99](https://github.com/xmxxc/agent-router/pull/99) 留作实验参考。旧验收记录按 legacy-review 查，暂停方向按 parked 查。阶段规格描述目标，已发布用法见 [README](../../README.md)。

- [范围决策](../adr/0001-native-conversations.md) · [术语](../../GLOSSARY.md) · [项目技能](../../.agents/skills/wfc/SKILL.md)
- [竞品实现与可复用的测试思路](references.md)

每次验收记录系统、宿主及 WFC 版本、启动方式、测试标记、事件顺序、期望、实际值与结论。用别名代替真实线程 ID，禁止贴真实会话、令牌和私人目录。
