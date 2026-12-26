# GitHub 工单

在仓库内用 gh 核对目标 xmxxc/agent-router。需求和进度以 GitHub Issues 为准，版本化规格在 docs/roadmap/。PR 默认不作为新需求分流。

- 先用 `gh issue view 100` 找到当前阶段，再用 `gh issue view NUMBER --comments` 查证据。新建前搜索同类旧票。
- 通过 `gh issue create --parent 100 --blocked-by NUMBER --title TITLE --body-file FILE` 添加依赖任务。无依赖时省略 blocked-by，其他路线使用对应父票。
- 用 `gh issue view NUMBER --json blockedBy` 查看原生依赖，仅未关闭的前置票阻塞。同步检查阶段放行条件。
- 用 `gh issue edit` 调整分流。通过 `gh issue comment` 记录测试命令、脱敏证据与缺口，再按验收结果决定是否关闭。
