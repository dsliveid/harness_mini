# 子 Agent 终止归因与状态判定契约（SUBAGENT_TERMINATION_STATUS_SPEC）

> 版本 v1.0 · 2026-12-04
> 触发事故：会话 `1afc79ecd28e4498b93f75d19de3cfb8` 中，用户手动停止会话导致两个子 Agent 被级联 `cancelled`，
> 但 `wait_subagents` 返回「✅ 所有目标子 Agent 执行完毕并已提交交付报告」开头、正文却是「任务因步数耗尽或外部取消终结」，
> 主模型据此向用户断言「两个子 Agent 都因步数耗尽而中断」——完全错误的归因。

## 1. 为什么需要这份契约

历史上「子 Agent 为什么结束」这一事实**没有被持久化**，只能靠：
- `sessions.status`（`cancelled` / `failed` / `completed` / `interrupted`）——粒度太粗，`cancelled` 同时覆盖"用户停止"与"父级联停止"；
- 扫描 messages 中是否存在 `role=system` 且含「已达到最大步数」——只有走到 `run_loop` 尾部才写，**用户中途停止时根本不写**。

导致 `cancelled` 的两种成因（步数耗尽 / 外部停止）在数据层不可区分，文案层又被硬编码合并成一句
「任务因步数耗尽或外部取消终结」，模型倾向取前半句，于是把"你手动停止"误读成"步数耗尽"。

## 2. 终止原因（termination cause）

**存储位置**：`session_kv` 表，键 `termination_cause`，会话级隔离。

> ⚠️ `session_kv` 物理落在 `sessions/<session_id>/session.db`，**必须**通过 `AppState::with_session_db` 读写。
> 用 catalog 句柄（`state.db.lock()`）写入会落到另一个库，后续 `wait_subagents` 读不到。
> 既有 `delivered_outcome`（`agent.rs` 收尾块）就是这种偏差写法，**不要照抄**。

| 值 | 含义 | 唯一写入出口 |
|---|---|---|
| `step_limit` | 达到运行步数预算且未追加步数 | `agent.rs` run_loop 循环末尾 `max_steps` 收尾分支 |
| `user_stop` | 用户手动停止该会话 | `commands::stop_run` |
| `parent_stopped` | 随父会话停止被级联终止 | `agent::stop_session_ext` 的 cascade 子会话分支 |
| （键不存在） | 非终止性结束，走原有 `completed` / `failed` / `interrupted` 语义 | — |

**死锁铁律**：`with_session_db` 在 `storage_mode = single` 下内部会 `self.db.lock()`。
因此**任何持有 `state.db` 锁的代码块内都禁止调用** `set_termination_cause` / `termination_cause`。
`wait_subagents`、`get_subagent_status`、协作者状态路径均已在进入锁前预取为 `HashMap<String, Option<String>>`。

**为何 `user_stop` 不写进 `stop_session_ext` 入口**：该函数还被 `retry_turn` / `continue_turn` / `task::pause_long_task` 复用，
那些场景不是"用户停止"，误写会让归因失真。归因只能写在对应用户命令的入口。

## 3. 状态判定：唯一权威入口

`tools/subagent.rs::determine_subagent_status(&SubagentStatusFacts) -> SubagentVerdict`

`SubagentVerdict.delivered: bool` 是"能否计入成功交付"的**唯一口径**，禁止在别处重复定义。

**判定优先级（顺序本身即是修复核心，勿随意调整）**：

1. `has_pending_approval` → `pending_approval`（按 `approval_is_step` 分流文案）
2. `is_running` → `running`
3. `termination_cause == step_limit` **或** `has_max_steps_msg` → `max_steps_reached`
4. `termination_cause == user_stop` / `parent_stopped` / `status == cancelled` → `cancelled`
5. `status == failed` → `failed`
6. `has_valid_report` 或 `status == completed` → `completed`（**唯一 `delivered = true`**）
7. 其余 → `interrupted`

> 第 3 步必须先于第 4 步。历史 bug 中 `has_max_steps_msg` 排在 `cancelled` 之后，`cancelled` 抢先命中，步数归因被吞掉。

**文案要求**：
- `cancelled` 必须显式声明「非步数耗尽」，并按 cause 区分「已被用户手动停止」/「随父会话级联停止」；
- `pending_approval` 必须区分「等待用户工具审批放行」与「等待用户步数审批放行」，
  **严禁**再用「等待用户步数审批中」这种无差别表述（本次事故的语义污染源）。

## 4. 批次结论四分支

`wait_subagents` 输出顶部结论按严格顺序择一：

1. `is_timed_out || any_still_running` → 「⚠️ 部分子 Agent 已提交阶段成果或等待安全审批」
2. `cancelled_only`（全部子任务均为 cancelled）→ 「⛔ 目标子 Agent 已被停止/取消，未交付任何报告」，
   并明示**这不是步数预算耗尽**，提示模型如实向用户说明，禁止表述为「步数耗尽」
3. `any_not_delivered` → 「⚠️ 部分子 Agent 未生成交付报告已中止」，指引按归因区分四类成因
4. 仅当无超时、无运行中、无任何未交付 → 「✅ 所有目标子 Agent 执行完毕并已提交交付报告」

> 历史 bug：`any_interrupted_or_failed` 只在 `interrupted` / `failed` 时置位，`cancelled` 不计入，
> 于是全量取消反而落进 ✅ 分支，形成"假成功"。

## 5. 回归护栏

`tools/subagent.rs::termination_status_tests` 共 8 个用例，必须全绿：

```
cargo test --manifest-path src-tauri/Cargo.toml termination_status_tests
```

关键回归断言：
- `(status=cancelled, 无 max_steps 痕迹)` → `cancelled` 且 `delivered=false`，文案**不含**肯定性「因步数耗尽」，**必须含**「非步数耗尽」
- `(cause=step_limit, status=cancelled)` → `max_steps_reached`（优先级生效）
- `(cause=user_stop)` → 文案含「已被用户手动停止」
- `(cause=parent_stopped)` → 文案含「随父会话级联停止」
- `(approval_is_step=false)` → 文案含「工具审批」且**不含「步数」**
- `(approval_is_step=true)` → 文案含「步数审批」

## 6. 改动边界

本契约只覆盖「结束原因如何表达」，**不改变**：
- 步数预算机制本身（`max_steps` 的设定与追加）；
- 审批挂起与放行流程；
- 前端事件契约（`subagent:update` 的 `status` 值域仍为 `cancelled` / `failed` / `completed` 等，未新增取值）。

---

# 7. 前端展示契约（v1.1 · 2026-12-04 补充）

## 7.1 事故：后端已正确、UI 仍显示成功

会话 `5681c02f5c584f1fada39be6fce5f642` 的 **8 个子会话全部 `status=cancelled`**，
但 UI 4 张子任务卡片**全部显示绿色对勾「已完成」**。后端 `wait_subagents` 已能正确叙述"被级联终止"，
UI 却仍是成功态——**两层事实不一致**。

根因在 `src/components/SubprocessBranchTree.tsx` 的三处「else 当成成功」三元兜底：

| 位置 | 缺陷写法 | 后果 |
|---|---|---|
| 卡片状态（原 162-172） | `status === "failed" ? 已终止 : 已完成` | `cancelled`/`interrupted`/`stopped` 落 else → 假成功 |
| 群组徽章（原 433-435） | `every(it => it.status !== "failed")` | `cancelled` 被算作完成 → 点亮「全部就绪」 |
| 主进程根节点（原 513） | `anyRunning ? 协调分派中 : 派生调度完成` | 只要不在跑就宣称调度完成 |

这与后端缺陷（`any_interrupted_or_failed` 不计入 `cancelled` → else 输出 ✅）**完全同构**，
是同一反模式在前后端各犯一次。

## 7.2 解决方式：后端下发判定，前端零判断

`Session` 增加三个**读取时计算、不落库**的派生字段（`#[serde(default)]`，DB 读写不感知）：

| 字段 | 语义 |
|---|---|
| `subagentStatusCode` | `pending_approval` \| `running` \| `max_steps_reached` \| `cancelled` \| `failed` \| `completed` \| `interrupted`；非子会话为 `null` |
| `subagentStatusLabel` | 已本地化文案，与 `wait_subagents` 完全同源 |
| `subagentDelivered` | 是否计入成功交付——**前端渲染成功态的唯一依据** |

填充点：`tools/subagent.rs::enrich_session_subagent_status(state, workspace, &mut [Session])`，
在 IPC 出口 `list_subagents` / `list_collaborators` / `list_subprocesses` 调用，
内部复用同一个 `determine_subagent_status`，**禁止复制判定分支**。

> ⚠️ 调用方必须**先释放 `state.db` 锁**再调 `enrich`（其内部走 `with_session_db`，持锁会死锁）。

## 7.3 前端铁律

1. **唯一映射入口**：所有子 Agent 状态展示必须走 `src/utils/subagentStatus.ts`
   （`resolveSessionStatus` 个体 / `resolveSubagentGroup` 批次），禁止在组件内 if-else 推导。
2. **禁止 else 兜底成功态**：`isSuccess` 只能来自映射函数；任何 else / default 分支必须是中性态。
3. **缺数据降级**：`subagentStatusCode` 为空（老数据、未覆盖的 IPC 出口）时映射为「待推进」灰点，
   **绝不允许**伪装成成功。这是本次事故的加固点——"缺数据"不得被读作"成功"。
4. **双重保险**：即使 `code === "completed"`，也必须 `delivered !== false` 才点亮成功态。

已统一改造的渲染点：`SubprocessBranchTree`（卡片/群组/根节点）、`SubagentBar`、`SubagentView`、
`CollaboratorBar`。
`SubprocessView` 经核查为显式枚举 `failed\|cancelled\|interrupted\|completed` 且 else 给中性「待推进」，
本身无缺陷，未改动。

## 7.4 回归护栏

```
grep -rn "status !== \"failed\"" src/components/   # 必须零命中（该写法即缺陷根源）
npx tsc --noEmit && npm run build                  # 必须全绿
```

现场推演（`5681c02f…` 8 个 cancelled 子会话）：卡片 →「已终止」、群组徽章 ≠「全部就绪」、
根节点 ≠「派生调度完成」；对照组 `status=completed` 且有报告者仍显示「已完成」绿勾。
