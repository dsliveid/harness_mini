# 统一审批侧栏与人机协同中枢 + 子 Agent 并行槽位治理技术规范
# Unified Approval Sidebar & Sub-Agent Parallel Slot Governance Specification

> **文档版本**：v1.0（2026-12-04）
> **触发来源**：会话 `be04998b9bb94b9a97da6fc1ee65dd8e` 暴露的两个线上缺陷
> **取代关系**：本规范取代 `TOKEN_CONTEXT_MANAGEMENT_AND_COMPACTION_SPEC.md` 第五章「可视化自动压缩与人机协同工作流」中**前端确认卡片位置与倒计时控制**的相关描述（压缩确认卡片由会话内嵌横幅迁至右侧统一审批坞，并新增可暂停倒计时能力）；该文档其余章节（Token 计量、压缩范围评估、截断兜底、持久化契约）**继续有效**。

---

## 目录

- [一、问题背景与缺陷实证](#一问题背景与缺陷实证)
  - [1.1 问题一：子 Agent「10 槽位」统计口径错误](#11-问题一子-agent10-槽位统计口径错误)
  - [1.2 问题二：审批「显示不出来」的多层叠加缺陷](#12-问题二审批显示不出来的多层叠加缺陷)
- [二、需求定义与作用域铁律](#二需求定义与作用域铁律)
- [三、问题一实施方案：并行槽位治理](#三问题一实施方案并行槽位治理)
- [四、问题二实施方案：统一审批侧栏架构](#四问题二实施方案统一审批侧栏架构)
  - [4.1 归属模型](#41-归属模型)
  - [4.2 权威数据源与 IPC 契约](#42-权威数据源与-ipc-契约)
  - [4.3 生命周期状态机](#43-生命周期状态机)
  - [4.4 可暂停倒计时机制](#44-可暂停倒计时机制)
  - [4.5 最大步数审批：自动通过与护栏](#45-最大步数审批自动通过与护栏)
  - [4.6 压缩策略统一](#46-压缩策略统一)
  - [4.7 前端结构与双入口策略](#47-前端结构与双入口策略)
  - [4.8 必须补齐的事件广播](#48-必须补齐的事件广播)
- [五、完整改动清单](#五完整改动清单)
- [六、验收标准与回归场景](#六验收标准与回归场景)
- [七、遗留风险与设计取舍](#七遗留风险与设计取舍)

---

## 一、问题背景与缺陷实证

### 1.1 问题一：子 Agent「10 槽位」统计口径错误

**用户期望**：限制「并行运行中的子任务数量」。
**实际行为**：限制「该父会话下历史累计创建过的子会话条数」。

#### 根因代码

`src-tauri/src/tools/subagent.rs:230-243`：

```rust
let subs = crate::store::list_subagents(&db, parent_id)?;
(p, subs.len())                          // ← 全表条数直接当并发数
...
if current_subs_count >= 10 {
    return Err("子 Agent 数量已达上限 (10)，请等待部分子任务完成或停止后再创建。".into());
}
```

`src-tauri/src/store.rs:2441-2445`：

```rust
"SELECT {SESSION_COLS} FROM sessions WHERE parent_session_id = ?1 ORDER BY created_at ASC"
```

该 SQL 存在三重缺陷：

| 编号 | 缺陷 | 后果 |
|---|---|---|
| A | **无 `status` 过滤** | 已完成 / 已取消 / 已失败的子会话永久占坑，永不释放 |
| B | **无 `session_type` 过滤** | 常驻协作者（`collaborator`）被错误计入子 Agent 配额 |
| C | **未使用既有的运行态判定** | 项目已有 `agent::is_run_active`（`agent.rs:144`），却改用"数据库行数"这种与并发无关的指标 |

**缺陷 B 的证据**（同文件兄弟函数均带类型过滤，唯独此处不带）：

- `store.rs:2453-2457` `list_collaborators` → `AND session_type = 'collaborator'`
- `store.rs:2465-2469` `list_subprocesses` → `AND session_type IN ('subprocess', 'subagent')`
- `store.rs:2441-2445` `list_subagents` → **无任何类型过滤**

此外，落库时 `create_subagent_session` 实际写入的是 `session_type = "subprocess"`（`store.rs:2928`，经 `create_subprocess_session` 转调），**函数名与库内类型名本就名实不符**，进一步说明该查询口径不可信。

**文案自相矛盾**：错误提示为"请等待部分子任务完成或停止后再创建"，但子任务完成后计数并不会减少——这正是用户观察到"完成也算在内"的直接原因。

#### 旁路缺口

UI 创建路径 `commands.rs:1310 spawn_subagent` **完全没有配额校验**（仅校验递归深度 `parent_session_id.is_some()`）。说明该限制语义不一致，仅挂在 Agent 工具调用路径上。

---

### 1.2 问题二：审批「显示不出来」的多层叠加缺陷

#### 根因 1：`step_extension` 类型审批在子任务视图内**根本没有渲染组件**

`agent.rs:1660-1700` 中，子任务步数耗尽时：

```rust
let event_id = uuid::Uuid::new_v4().to_string();
let step_req = crate::models::ApprovalRequest { event_id: event_id.clone(), ... };
let decision = crate::approval::request_step_approval(app, &state, step_req).await;  // 无限期挂起
```

- `event_id` 是**随机 UUID，不对应任何工具事件**；
- `ToolCard.tsx:2289` 的渲染条件是 `ev.status === "pending_approval" && <ApprovalSection/>` → **无宿主卡片可挂**；
- 全项目唯一渲染点是 `ChatView.tsx:44-51, 399`：

```tsx
const stepApprovalReq = useMemo(() => {
  if (!currentId) return null;
  return Object.values(approvals).find(
    (a) => a.sessionId === currentId && (a.kind === "step_extension" || ...)
  ) ?? null;
}, [currentId, approvals]);
...
{stepApprovalReq && !readOnly && <StepApprovalCard request={stepApprovalReq} />}
```

`currentId` 是**父会话 ID**。而 `SubagentView.tsx` / `CollaboratorView.tsx` **均未引入 `StepApprovalCard`**（全文 grep 无任何 approval 相关渲染）。

→ **子任务步数挂起时：主视图不匹配、子视图无组件，审批按钮彻底不存在**，但后端 `get_subagent_status` 仍会显示「🟡 等待用户审批中」（`tools/subagent.rs:348-349, 414-418`）。

#### 根因 2：前端错过审批事件后**无法自愈**

审批进入 `store.approvals` 依赖两条路径：

1. 实时事件 `onApprovalRequest`（`store.ts:2287`）
2. 快照补拉 `syncSessionActiveState` → `activeState.pendingApproval`（`store.ts:1352`）

但子任务面板的补拉带守卫（`CollaboratorView.tsx:158-167`）：

```tsx
if (collaboratorId && !useStore.getState().messages[collaboratorId]) {
  ipc.getMessages(...);
  void useStore.getState().syncSessionActiveState(collaboratorId);
}
```

**消息已缓存过就不再拉快照**。而 `CollaboratorBar.tsx:326` 打开子任务走 `setActiveSubprocessId`，该动作**不触发** `syncSessionActiveState`（只有 `setActiveSubagentId` 在 `store.ts:3366` 触发）。

→ 一旦审批事件发出时前端未就绪，之后反复进出子任务也永远补不回来，只能重启应用。

且后端 `PendingApproval`（`lib.rs:48-51`）**只存 `session_id + tx`**：

```rust
pub struct PendingApproval {
    pub session_id: String,
    pub tx: oneshot::Sender<Decision>,
}
```

无法回放完整请求，也不存在「列出某会话树所有待审批」的 IPC 命令 → 前端没有权威兜底源。

#### 根因 3：快照与状态残留制造「幽灵待审批」

| 位置 | 缺陷 |
|---|---|
| `commands.rs:1987-1994` `respond_approval` | 成功分支**不 emit `approval:resolved`** → 快照 pending 永不清除，重进会话又被拉回 → 显示"待审批"但点击报「审批请求不存在或已处理」 |
| `agent.rs:278-281` `stop_run` | `approvals.lock().retain(...)` 清理挂起审批 **不广播 `approval:resolved`** → 前端 `store.approvals` 永久残留 |
| `approval.rs:60-64` `request_approval` | 300 秒超时**静默 `Decision::Deny(None)`，不发任何事件** → 后端已清、前端仍挂 |
| `snapshot.rs:57` | `pending_approval: Option<ApprovalRequest>` 是**每会话单值** → 同会话「工具审批 + 步数扩展」并存时互相覆盖 |

#### 根因 4：前端把 `pending_approval` 归为 `idle`，导致过程抽屉折叠

`store.ts:2537`：

```tsx
let effectiveRunStatus = p.status === "running" ? ("running" as const) : ("idle" as const);
```

而 `agent.rs:1695-1698` 在挂起时 emit 的正是 `run:status: "pending_approval"`。于是 `ExecutionProcessBlock.tsx:815`：

```tsx
const isOpen = userToggled !== null ? userToggled : (isRunning || isRequiresIntervention);
```

过程抽屉**默认折叠**，内嵌审批条被一起藏起来；顶栏还显示"已完成"，误导性更强。

#### 根因 5：压缩的前端倒计时是**纯装饰**，无法暂停

`context/governance.rs:699`：

```rust
match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
    Ok(Ok(d)) => { ...; d }
    _ => {
        state.compactions.lock().remove(&event_id);
        state.snapshot.set_pending_compaction(session_id, None);
        state.emit("compaction:timeout", json!({ ..., "autoApplied": true }));
        CompactionDecision { approved: true, final_summary: initial_summary.clone() }
    }
}
```

这是**服务端硬超时**。前端 `CompactionBanner.tsx:52-68` 的倒计时只调 `onCompactionTimeout`（`store.ts:2321`）改本地 `timedOut` 标记，**后端毫不知情**。

→ 用户「点开详情暂停倒计时」的需求**无法在前端实现**，必须改造后端等待机制。

#### 根因 6：自动应用后无法常驻

超时分支执行了 `state.compactions.lock().remove(&event_id)` 与 `snapshot.set_pending_compaction(None)`（`governance.rs:705-706`）。而前端 `onCompactionTimeout` 只是本地标记 `timedOut: true` 保留卡片（`store.ts:2321-2335`）——**这份"已自动应用待告知"状态只活在当前窗口内存**。切会话再回来或重启后，条目凭空消失，违背「自动通过的保持常驻，只有确认后才消失」。

#### 根因 7：子任务压缩完全静默，且协作者行为不一致

`agent.rs:1733-1737`：

```rust
let confirm_policy = if is_subagent || session.session_type == "subprocess" {
    crate::context::CompactionConfirmPolicy::AutoApplySilent
} else {
    crate::context::CompactionConfirmPolicy::PromptUserWithTimeout
};
```

- 子任务走 `AutoApplySilent`（`governance.rs:669-683`）→ **完全静默、不下发任何 request 事件**，侧栏无从展示；
- 常驻协作者的 `session_type` 是 `'collaborator'`，**不在判定条件内** → 走 `PromptUserWithTimeout`，与子任务行为割裂。

---

## 二、需求定义与作用域铁律

### 2.1 需求清单

| 编号 | 需求 | 来源 |
|---|---|---|
| R1 | 子 Agent 上限只统计**并行运行中**的子任务，终态不占坑 | 用户确认 |
| R2 | 主任务与子任务**各自独立配额，互不影响** | 用户确认 |
| R3 | 所有审批（工具 / 步数扩展 / 压缩）统一汇总到**归属会话右侧侧栏** | 用户确认 |
| R4 | 侧栏审批**只在归属会话显示**，绝不串到其他对话 | 用户确认 |
| R5 | 站在子任务视图内，也能就地批准其审批 | 用户确认 |
| R6 | 压缩确认显示倒计时；点「查看」开详情弹窗并**暂停倒计时、转手动模式** | 用户确认 |
| R7 | 自动应用后条目**常驻侧栏**，只有用户确认后才消失 | 用户确认 |
| R8 | 最大步数审批 **30 秒自动通过、默认追加 50 步** | 用户确认 |
| R9 | 自动续跑护栏：同会话累计自动 3 次后转人工；人工确认后**计数重置**；**会话级、主子互不影响** | 用户确认 |
| R10 | 子任务压缩也进侧栏，与主会话**同一流程** | 用户确认 |
| R11 | 协作者与子任务走**同一流程** | 用户确认 |

### 2.2 作用域铁律（不可违背）

> **侧栏审批条的可见性条件唯一且仅有一个：`item.ownerSessionId === currentId`。**

由此自然推导出四种场景：

| 场景 | `sessionId` | `ownerSessionId` | 当前查看 | 侧栏是否显示 |
|---|---|---|---|---|
| 主会话 A 自己的工具审批 | A | A | A | ✅ |
| 站在子任务 B 视图，B 触发审批 | B | A | B（主栏显示 B） | ✅ 显示在主会话侧栏 |
| 子任务 B 后台等审批，未打开 B | B | A | A | ✅ 侧栏因待办自动弹出 |
| 切到无关会话 C | B | A | C | ❌ `owner(A) ≠ current(C)` |

审批条目**允许滞留在 `store`**（全局按 `eventId` 索引），但**渲染层严格过滤**，因此不可能出现跨会话串扰。

### 2.3 归属根会话的解析规则

```
owner_session_id = session.parent_session_id ?? session.id
owner_session_title = 该 owner 会话的 title
owner_session_role  = session.subagent_role（子会话）/ None（主会话自身）
```

即**无论多深的派生，一律归到根会话**（当前架构已禁止递归派生，深度恒为 1，规则简单可靠）。

---

## 三、问题一实施方案：并行槽位治理

### 3.1 新增计数函数

`src-tauri/src/store.rs` 新增：

```rust
/// 统计指定父会话下「真正并行运行中」的子会话数量。
/// 口径严格性说明（对齐 list_collaborators / list_subprocesses）：
/// 1. 类型过滤：仅 subprocess / subagent，排除 collaborator（常驻协作者不占并行槽位）
/// 2. 终态排除：completed / cancelled / failed / interrupted / stopped 一律不占坑
/// 3. 按 parent_session_id 隔离：主任务与子任务体系天然互不影响
pub fn count_parallel_children(conn: &Connection, parent_session_id: &str) -> Result<usize, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM sessions
          WHERE parent_session_id = ?1
            AND session_type IN ('subprocess', 'subagent')
            AND status NOT IN ('completed', 'cancelled', 'failed', 'interrupted', 'stopped')",
        params![parent_session_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n as usize)
    .map_err(|e| e.to_string())
}
```

**终态集合判定依据**：`interrupted` / `stopped` 均表示运行已终止（见 `agent.rs:1004, 1045` 的置位逻辑），不应继续占用并行配额。

### 3.2 三处接入点

| 位置 | 现状 | 改造 |
|---|---|---|
| `tools/subagent.rs:237-243`（Agent 工具路径） | `list_subagents().len() >= 10` | 改用 `count_parallel_children` |
| `commands.rs:1310 spawn_subagent`（UI 路径） | **无配额校验** | 补齐同口径校验 |
| `commands.rs::restart_subagent` | 无校验 | 重启会把终态转回运行态（`agent.rs:414`），需同口径校验，避免绕过 |

**文案修订**：
```
并行子任务已达上限 (10 个)，请先收敛已派发的子任务再创建新的。
```
（去掉"等待完成后再创建"这类与实现不符的误导表述。）

### 3.3 常量收敛

```rust
// tools/subagent.rs 顶部
pub const MAX_PARALLEL_SUBAGENTS: usize = 10;
```
避免魔法数字散落在工具路径与 UI 路径中。

---

## 四、问题二实施方案：统一审批侧栏架构

### 4.1 归属模型

后端在构造审批请求时补齐归属字段，前端**零反查**即可判定归属。

`src-tauri/src/models.rs`：

```rust
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub event_id: String,
    pub session_id: String,             // 触发审批的会话（可能是子会话）
    pub tool_name: String,
    pub params: serde_json::Value,
    pub risk: String,
    pub preview: String,
    pub force_once: bool,
    #[serde(default)] pub risk_source: Option<String>,
    #[serde(default)] pub jev_reason: Option<String>,
    #[serde(default)] pub kind: Option<String>,
    #[serde(default)] pub step_data: Option<StepExtensionData>,

    // ---- v1.0 新增：归属与时限 ----
    /// 归属根会话（= parent_session_id ?? 自身 id），侧栏过滤的唯一依据
    #[serde(default)] pub owner_session_id: String,
    /// 归属会话标题（侧栏展示"来自哪个子任务"）
    #[serde(default)] pub owner_session_title: String,
    /// 触发方角色（子会话有值，主会话为 None）
    #[serde(default)] pub owner_session_role: Option<String>,
    /// 服务端权威截止时刻（epoch 毫秒）；0 表示无倒计时
    #[serde(default)] pub deadline_ms: u64,
}
```

`CompactionRequest` 同法补齐 `owner_session_id / owner_session_title / owner_session_role / deadline_ms`。

`#[serde(default)]` 保证**向下兼容**：旧事件载荷反序列化不失败。

**四个构造点全覆盖**：

| 文件:行 | 场景 |
|---|---|
| `agent.rs:1667` | step_extension 步数扩展 |
| `agent.rs:2735` | 普通工具审批 |
| `agent.rs:3026` | 意图决策质检审批 |
| `context/governance.rs:655` | 上下文压缩确认 |

审批属低频事件，每处额外查一次 `parent_session_id` 无热路径压力。

### 4.2 权威数据源与 IPC 契约

#### 4.2.1 挂起结构补全

`src-tauri/src/lib.rs`：

```rust
/// 等待用户审批的挂起请求
pub struct PendingApproval {
    pub session_id: String,
    pub owner_session_id: String,
    /// 完整请求，供 list_sidebar_pending 权威回放
    pub req: crate::models::ApprovalRequest,
    /// true = 已自动通过（如步数超时），条目常驻等待用户确认
    pub settled: bool,
    /// settled 时的附加说明（如"已自动追加 50 步"）
    pub settled_note: Option<String>,
    pub tx: tokio::sync::oneshot::Sender<Decision>,
}

/// 等待用户确认的上下文自动压缩挂起请求
pub struct PendingCompaction {
    pub session_id: String,
    pub owner_session_id: String,
    pub req: crate::models::CompactionRequest,
    pub settled: bool,
    pub tx: tokio::sync::oneshot::Sender<crate::models::CompactionDecision>,
    /// 暂停标志：置位后进入手动模式，永不自动超时
    pub pause_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
```

**关键设计**：`settled = true` 时条目**仍保留在 map 中**，仅等待用户点「确认/我知道了」才 remove。这直接满足 R7（自动应用后常驻）。

#### 4.2.2 权威列表命令

```rust
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SidebarPendingItem {
    #[serde(rename = "approval")]
    Approval {
        req: crate::models::ApprovalRequest,
        settled: bool,
        settled_note: Option<String>,
    },
    #[serde(rename = "compaction")]
    Compaction {
        req: crate::models::CompactionRequest,
        settled: bool,
    },
}

/// 列出某归属会话下所有待办（含已自动通过待确认的）。
/// 全部来自内存 map，天然不产生幽灵条目：remove 即消失。
#[tauri::command]
pub fn list_sidebar_pending(
    state: State<'_, crate::AppState>,
    owner_session_id: String,
) -> Result<Vec<SidebarPendingItem>, String> { ... }
```

#### 4.2.3 新增控制命令

```rust
/// 暂停压缩倒计时（点「查看」时调用），转为手动模式
#[tauri::command]
pub fn pause_compaction(state: State<'_, crate::AppState>, event_id: String) -> Result<(), String>;

/// 用户确认「已自动应用」的条目（settled 态），移除并广播 resolved
#[tauri::command]
pub fn acknowledge_settled(state: State<'_, crate::AppState>, event_id: String) -> Result<(), String>;
```

#### 4.2.4 快照降级

`snapshot.rs:57` 的 `pending_approval: Option<_>` **保留但降级为辅助**（用于快速判断 is_running 等）。权威源改为 `list_sidebar_pending`。这样根因 3 的"单值互相覆盖"不再影响正确性。

### 4.3 生命周期状态机

```mermaid
stateDiagram-v2
    [*] --> Pending: request_* 挂起(tx 入 map)
    Pending --> Manual: 点「查看」→ pause(转手动, 无超时)
    Pending --> Settled: 倒计时到期自动通过
    Manual --> Resolved: 人工确认/拒绝
    Pending --> Resolved: 人工确认/拒绝
    Settled --> Resolved: 用户点「我知道了/确认」
    Resolved --> [*]: remove + emit resolved

    note right of Settled
      条目保留在 map
      切会话/重启仍可由 list_sidebar_pending 拉回
      仅"确认"才移除 → 满足 R7
    end note

    note right of Manual
      后端 pause_flag=true
      永不自动超时，纯人工
    end note
```

### 4.4 可暂停倒计时机制

#### 4.4.1 后端改造：可重入 deadline 循环

`context/governance.rs` 中一次性 `tokio::time::timeout` 替换为：

```rust
let pause_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
// ... 存入 PendingCompaction.pause_flag ...

let mut rx = rx;
let decision = loop {
    // ① 手动模式：纯等待用户操作，永不超时
    if pause_flag.load(std::sync::atomic::Ordering::SeqCst) {
        break (&mut rx).await.ok();
    }
    // ② 检查截止
    let now = chrono::Utc::now().timestamp_millis() as u64;
    if now >= deadline_ms {
        // 自动应用：不删条目，置 settled 常驻
        break None;   // 走自动分支
    }
    // ③ 短轮询等待，便于及时感知 pause 置位
    let remain = std::time::Duration::from_millis(deadline_ms - now);
    match tokio::time::timeout(remain.min(std::time::Duration::from_millis(500)), &mut rx).await {
        Ok(Ok(d)) => break Some(d),          // 用户操作
        Ok(Err(_)) => break Some(CompactionDecision { approved: false, final_summary: String::new() }),
        Err(_) => continue,                  // 回环重查 pause 标志
    }
};
```

**正确性说明**：`&mut rx` 可用，因 `tokio::sync::oneshot::Receiver<T>: Unpin`（标准库 blanket impl）。500ms 轮询粒度对"点查看即暂停"体感无延迟。

#### 4.4.2 `deadline_ms` 权威化

前端**不得**用本地 `Date.now()` 做时间基准。所有倒计时一律：

```ts
const remainingMs = Math.max(0, req.deadlineMs - Date.now());
```

这修复根因 5 中"事件到达延迟导致倒计时虚高"与"重开窗口倒计时归零"两个漂移问题。

#### 4.4.3 前端倒计时组件统一

`ApprovalDock` 与 `StepApprovalCard` 共用倒计时 hook：

```ts
function useDeadlineCountdown(deadlineMs: number | undefined, paused: boolean) {
  const [remain, setRemain] = useState(() => Math.max(0, (deadlineMs ?? 0) - Date.now()));
  useEffect(() => {
    if (!deadlineMs || paused) return;
    const tick = () => setRemain(Math.max(0, deadlineMs - Date.now()));
    tick();
    const t = setInterval(tick, 500);
    return () => clearInterval(t);
  }, [deadlineMs, paused]);
  return remain;
}
```

### 4.5 最大步数审批：自动通过与护栏

#### 4.5.1 30 秒自动通过、默认 50 步

`approval.rs::request_step_approval`（原为无限期 `rx.await`）：

```rust
pub async fn request_step_approval(
    _app: &tauri::AppHandle,
    state: &crate::AppState,
    req: ApprovalRequest,
) -> Decision {
    let (tx, mut rx) = oneshot::channel();
    let can_auto = {
        let mut counts = state.auto_step_ext_count.lock();
        let c = counts.entry(req.session_id.clone()).or_insert(0);
        if *c >= AUTO_STEP_EXT_LIMIT { false } else { true }   // 护栏：≥3 次转人工
    };

    if !can_auto {
        // 无超时，纯人工等待
        state.approvals.lock().insert(req.event_id.clone(), PendingApproval { ... });
        state.emit("approval:request", &req);
        return match rx.await { Ok(d) => d, Err(_) => Decision::Deny(Some("审批通道已关闭".into())) };
    }

    // 有自动额度：30 秒后自动 +50 步
    let deadline_ms = now_ms() + 30_000;
    let req = ApprovalRequest { deadline_ms, ..req };   // 带截止时刻下发
    state.approvals.lock().insert(req.event_id.clone(), PendingApproval { ... });
    state.emit("approval:request", &req);

    match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok(d)) => {
            // 人工确认 → 重置该会话计数（R9）
            state.auto_step_ext_count.lock().insert(req.session_id.clone(), 0);
            d
        }
        Ok(Err(_)) => Decision::Deny(Some("审批通道已关闭".into())),
        Err(_) => {
            // 自动通过：计数 +1，保留 settled 条目供侧栏常驻展示
            *state.auto_step_ext_count.lock().entry(req.session_id.clone()).or_insert(0) += 1;
            mark_settled(&state, &req.event_id, "已自动追加 50 步并继续运行");
            state.emit("approval:auto_granted", json!({ "eventId": req.event_id, "sessionId": req.session_id, "extraSteps": 50 }));
            Decision::AllowStepExtension(50)
        }
    }
}
```

**`agent.rs` 零改动**：`agent.rs:1700-1720` 已有 `Decision::AllowStepExtension(extra_steps)` 分支，会走"原地热续跑"（`set_session_max_steps` + `continue`）。

#### 4.5.2 护栏计数（会话级）

```rust
// AppState 新增
pub auto_step_ext_count: Mutex<HashMap<String, u32>>,

// 常量
pub const AUTO_STEP_EXT_LIMIT: u32 = 3;      // 累计自动 3 次后转人工
pub const AUTO_STEP_EXT_EXTRA: u32 = 50;
```

**会话级隔离证明**：key 是 `req.session_id`，主会话与各子会话天然是不同的 key，**主子互不影响**（严格满足 R9）。人工确认分支显式重置为 0。

内存态即可，重启归零可接受（不影响正确性，仅影响"重置"的持久性）。

#### 4.5.3 前端默认值

`StepApprovalCard.tsx:19`：

```tsx
const [extraSteps, setExtraSteps] = useState<number>(50);   // 20 → 50，与自动值一致
```
同时在卡片上展示倒计时（`useDeadlineCountdown`）与护栏提示文案（"本会话已自动续跑 N/3 次"）。

### 4.6 压缩策略统一

`agent.rs:1733` 改造：

```rust
// 改造前：is_subagent || session_type == "subprocess" → AutoApplySilent
// 改造后：凡有父会话（subprocess / subagent / collaborator）一律走统一确认流程
let is_child_session = session.parent_session_id.is_some()
    || session.session_type == "subprocess"
    || session.session_type == "subagent"
    || session.session_type == "collaborator";

let confirm_policy = if is_child_session {
    // R10 / R11：子任务与协作者压缩统一进侧栏，与主会话同一流程
    crate::context::CompactionConfirmPolicy::PromptUserWithTimeout
} else {
    crate::context::CompactionConfirmPolicy::PromptUserWithTimeout
};
```

⚠️ 两个分支实际相同后，可简化为直接使用 `PromptUserWithTimeout`；`AutoApplySilent` 保留给**手动触发压缩**（`commands::trigger_compaction`）等无界面等待场景，避免误改为阻塞。

**注意**：压缩在 `_step == 0` 处调用且 `await`，若子会话压缩改为等待用户，会**阻塞子 Agent 推进**最多 30 秒（超时自动应用后继续）。这是用户明确接受的代价（R10）。但**必须**确保：压缩的 `owner_session_id` 指向根会话，以便在主会话侧栏可见——否则子任务压缩等待时用户看不到入口，会白白空等到超时。

### 4.7 前端结构与双入口策略

#### 4.7.1 组件拓扑

```mermaid
flowchart TB
    App["App.tsx"] --> Main["主栏 ChatView"]
    App --> SideContainer["侧栏容器 (activeSideId 判定)"]
    SideContainer --> Dock["ApprovalDock (新增·常驻)"]
    SideContainer --> Collab["CollaboratorView (会话详情)"]

    Dock --> A1["ApprovalItem: 工具审批"]
    Dock --> A2["ApprovalItem: 步数扩展(带倒计时)"]
    Dock --> A3["CompactionItem: 压缩(带倒计时)"]

    A1 -.共享 store.approvals.-> ToolCard["ToolCard.ApprovalSection (就地副本)"]
    A2 -.共享 store.approvals.-> ChatView["ChatView 吸底卡 (就地副本)"]
    A3 --> Modal["CompactionDetailModal (新增·打开即暂停)"]
```

#### 4.7.2 关键：Dock 必须挂在容器层，不能塞进 `CollaboratorView` 内部

`CollaboratorView.tsx:342` 存在早退分支：

```tsx
if (!collab) {
  return (<div>未找到该会话或已被移除</div>);
}
```

若 Dock 塞在其内部，「后台子任务等审批、但用户未打开它」时 `collab` 可能为空（会话不在缓存中），Dock 会一起被吞掉。→ **Dock 渲染在 `App.tsx:106` 那个侧栏容器 `<div>` 内、`CollaboratorView` 之上**。

#### 4.7.3 `activeSideId` 判定扩展

`App.tsx:49-53`：

```tsx
// 改造前：仅取决于打开了哪个会话
const activeSideId = hasValidParent ? (activeSubprocessId || activeCollaboratorId || activeSubagentId) : null;

// 改造后：存在归属当前会话的待办时，也强制显示侧栏
const hasPendingForCurrent = useStore((s) =>
  s.currentId ? Object.values(s.approvals).some((a) => a.ownerSessionId === s.currentId)
              || Object.values(s.pendingCompactions).some((c) => c.ownerSessionId === s.currentId)
              : false
);
const sidePanelVisible = hasValidParent && (Boolean(activeSideId) || hasPendingForCurrent);
```

侧栏宽度复用 `subagentPanelWidth`，无需新增 resize 逻辑。

#### 4.7.4 方案 A 双入口（保留就地副本）

| 载体 | 保留原因 |
|---|---|
| `ToolCard.ApprovalSection` | 命令/文件 diff 的上下文（周边思考、工具输出）仍可见，便于就地判断 |
| `ChatView` 吸底 `StepApprovalCard` | 主会话全屏对话时无需转头看侧栏 |
| `ApprovalDock`（新增） | 权威汇总，跨子任务统一处理 |

三者共享 `useStore(s => s.approvals)`，**一处批准另一处自动消失**（`approvalDone` 删除条目）。

#### 4.7.5 列表化修复

`ChatView.tsx:46` 的 `.find()` 只返回第一条 → 三个子任务同时等步数扩展时仅 1 条可见。改为全量渲染（`filter` + `map`）。

#### 4.7.6 去除缓存守卫

`CollaboratorView.tsx:158-167` 去掉 `!messages[collaboratorId]` 守卫，改为**每次进入都拉一次** `syncSessionActiveState`（轻量 IPC，只读内存快照），确保根因 2 的自愈路径生效。

### 4.8 必须补齐的事件广播

| 文件:行 | 现状 | 补发 |
|---|---|---|
| `commands.rs:1987-1994` `respond_approval` 成功分支 | 不 emit | `approval:resolved { eventId, sessionId }` |
| `agent.rs:278-281` `stop_run` 的 `retain` | 不广播 | 逐个 `approval:resolved` |
| `approval.rs:60-64` `request_approval` 300s 超时 | 静默 Deny | `approval:resolved { denied }` |
| `governance.rs` 自动应用分支 | emit timeout 但删条目 | **保留条目** + `settled = true` |
| 新增 `acknowledge_settled` | — | `approval:resolved` / `compaction:resolved` |

---

## 五、完整改动清单

### 后端（9 文件）

| 文件 | 变更 |
|---|---|
| `src-tauri/src/store.rs` | 新增 `count_parallel_children`（类型过滤 + 终态排除） |
| `src-tauri/src/tools/subagent.rs` | 配额校验改用并行计数；`MAX_PARALLEL_SUBAGENTS` 常量；文案修订 |
| `src-tauri/src/commands.rs` | `spawn_subagent`/`restart_subagent` 补配额校验；新增 `list_sidebar_pending`/`pause_compaction`/`acknowledge_settled`；`respond_approval` 补 emit + 计数重置 |
| `src-tauri/src/models.rs` | `ApprovalRequest`/`CompactionRequest` 增 `owner_*` 与 `deadline_ms`；新增 `SidebarPendingItem` |
| `src-tauri/src/lib.rs` | `PendingApproval`/`PendingCompaction` 补 `req`/`settled`/`pause_flag`；`AppState` 增 `auto_step_ext_count`；常量 |
| `src-tauri/src/approval.rs` | 四构造点填 owner；`request_step_approval` 加 30s 自动通过 + 50 步 + 3 次护栏 + 人工重置；`request_approval` 超时补 emit |
| `src-tauri/src/context/governance.rs` | 可暂停 deadline 循环；自动应用常驻；owner 字段；`deadline_ms` 下发 |
| `src-tauri/src/agent.rs` | 压缩策略统一（含 collaborator）；`stop_run` 补 resolved 广播 |
| `src-tauri/src/snapshot.rs` | `pending_*` 单值降级为辅助（注释说明权威源变更） |

### 前端（7 文件）

| 文件 | 变更 |
|---|---|
| `src/types.ts` | `ApprovalReq`/`CompactionReq` 增 `ownerSessionId`/`ownerSessionTitle`/`ownerSessionRole`/`deadlineMs`/`settled`/`settledNote` |
| `src/store.ts` | 新增 `loadSidebarPending`/`pauseCompaction`/`acknowledgeSettled`；`onCompactionTimeout` 保留条目为 settled；`onRunStatus` 保留 `pending_approval` 语义供折叠判定 |
| `src/components/ApprovalDock.tsx` | **新增**：三类条目列表 + 徽章 + 倒计时 + 操作 |
| `src/components/CompactionDetailModal.tsx` | **新增**：压缩详情弹窗（打开即 `pause_compaction`） |
| `src/App.tsx` | `sidePanelVisible` 判定；Dock 挂容器层 |
| `src/components/StepApprovalCard.tsx` | 默认 50 步；倒计时；护栏提示 |
| `src/components/ChatView.tsx` | 吸底卡列表化（`find` → 全量） |
| `src/components/CollaboratorView.tsx` | 去除消息缓存守卫，进入即同步待办 |

### 文档（2 文件）

| 文件 | 变更 |
|---|---|
| `docs/UNIFIED_APPROVAL_SIDEBAR_AND_SUBAGENT_SLOT_GOVERNANCE_SPEC.md` | **新增**：本规范 |
| `docs/TOKEN_CONTEXT_MANAGEMENT_AND_COMPACTION_SPEC.md` | 顶部补修订指向本规范（第五章相关段落被部分取代） |

---

## 六、验收标准与回归场景

### 6.1 构建自检

```bash
cargo check --manifest-path src-tauri/Cargo.toml
npx tsc --noEmit
npm run build
```

### 6.2 问题一回归

| 步骤 | 期望 |
|---|---|
| 同会话派生 10 个子任务 | 第 11 次报「并行子任务已达上限 (10 个)」 |
| 将其中 3 个置为 completed / cancelled | 可继续派生 3 个（终态不占坑） |
| 创建若干常驻 collaborator | **不占用**子 Agent 并行配额 |
| 主会话满额时开子任务 | 子任务体系配额独立，不受影响 |

### 6.3 问题二回归（三场景）

| 场景 | 期望 |
|---|---|
| ① 主会话工具审批 | 主会话侧栏 + ToolCard 就地副本同时出现；任一处批准，另一处同步消失 |
| ② 打开子任务视图，子任务触发步数扩展 | 主会话侧栏出现条目并标注来源子任务；子任务视图内也可批准 |
| ③ 子任务后台触发审批且未打开它 | 侧栏自动弹出；切到无关会话则**不显示** |

### 6.4 倒计时与常驻

| 步骤 | 期望 |
|---|---|
| 压缩条目倒计时归零 | 自动应用，条目**保持常驻**并标记"已自动应用" |
| 自动应用后点「我知道了」 | 条目消失 |
| 点「查看」打开详情弹窗 | 倒计时暂停，不再自动应用；后端进入手动模式 |
| 手动模式下确认/跳过 | 正常应用/放弃，条目消失 |
| 切会话后再回来 | settled 条目仍可从 `list_sidebar_pending` 拉回 |

### 6.5 护栏验证

| 步骤 | 期望 |
|---|---|
| 子任务步数耗尽 ×1 | 30s 后自动 +50 步，热续跑，侧栏留 settled 条目 |
| 连续自动 3 次 | 第 4 次**无倒计时**，纯人工等待 |
| 人工确认一次 | 计数重置为 0，后续可再自动 3 次 |
| 同时观察主会话 | 主会话计数不受子任务影响（反之亦然） |

---

## 七、遗留风险与设计取舍

| 风险 | 说明 | 处置 |
|---|---|---|
| **子任务压缩阻塞推进** | 压缩改为等待确认后，子 Agent 在 `_step==0` 处最多阻塞 30 秒 | 用户已明确接受（R10）；`deadline_ms` 保证超时必自动应用继续 |
| **无限自动续跑烧 token** | 若无护栏，全自动子任务可无限 +50 步 | 已加 3 次护栏（R9）；计数会话级隔离 |
| **内存态计数器重启归零** | `auto_step_ext_count` 未持久化 | 可接受；重启后自动额度恢复，不产生正确性问题 |
| **`snapshot` 单值覆盖** | 同会话多审批并存时快照只保留最后一个 | 权威源改为 `list_sidebar_pending`（map 遍历），快照仅辅助 |
| **500ms 轮询粒度** | 暂停响应最长延迟 500ms | 体感无差异；如需更快可降至 200ms |
| **`AutoApplySilent` 保留范围** | 手动触发压缩（`trigger_compaction`）仍走静默 | 该路径为显式用户操作，无需二次确认 |
