//! 审批管理：工具执行前，agent 在 Telegram 里发审批请求并等用户点击按钮。
//! 一轮（从首次请求审批到最终回复完毕）的审批记录合并到同一条「审批日志」消息：
//! 已决定的条目内联展示，最新待审批条目带「同意 / 拒绝」按钮，
//! 本轮结束时追加「🏁 本轮结束」尾注。
//! 记录内容全量渲染；追加新记录会超出单条消息上限时，冻结当前消息并另起一条继续记录；
//! 单条记录本身就超限时按约 4000 字符分块、逐块发消息，用户始终能看到完整内容。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rig::agent::hook::{AgentHook, DispatchAction, DispatchEvent, HookContext};
use serde_json::Value;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, MessageId};
use tokio::sync::{Mutex, oneshot};
use tokio::time::Duration;

use crate::send::{edit_md, send_md};
use crate::tools::edit::EditArgs;
use crate::tools::edit_algo::{self, Edit as EditData};
use crate::tools::read::DEFAULT_READ_LIMIT;
use crate::tools::{human_size, preview};

/// Telegram 单条消息上限 4096 字符
const MAX_MSG_LEN: usize = 4096;

/// 单条审批记录的决定结果
#[derive(Clone, Copy)]
enum Decision {
    Approved,
    Denied,
    Timeout,
    /// 被更新的审批取代（并行工具调用），自动按拒绝处理
    Superseded,
    /// 被用户停止（点了「🛑 停止」）
    Stopped,
}

/// 审批决定的结果：通过 oneshot 传给等待中的工具
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Denied,
    /// 用户点了停止按钮：应取消本轮
    Stopped,
    /// 审批超时（按拒绝处理）
    Timeout,
}

fn decision_label(d: Decision) -> &'static str {
    match d {
        Decision::Approved => "✅",
        Decision::Denied => "❌",
        Decision::Timeout => "⏰",
        Decision::Superseded => "🔀",
        Decision::Stopped => "⛔",
    }
}

/// 一条审批记录
#[derive(Clone)]
struct Entry {
    tool: String,
    detail: String,
    /// Some(id) 表示等待用户决定；None 表示已决定（见 decision）
    pending_id: Option<String>,
    decision: Option<Decision>,
}

/// 一个 chat 的审批日志：合并消息 id + 本轮全部记录
struct ChatLog {
    /// 0 表示日志消息还没发出去
    message_id: MessageId,
    entries: Vec<Entry>,
    /// 是否已追加「本轮结束」尾注；新一轮的首次审批会另起一条日志消息
    finished: bool,
    /// 是否已被用户停止（「⛔ 已停止」尾注）
    stopped: bool,
}

impl ChatLog {
    fn new() -> Self {
        Self {
            message_id: MessageId(0),
            entries: Vec::new(),
            finished: false,
            stopped: false,
        }
    }
}

/// 渲染日志文本与当前按钮对应的审批 id（无待审批项时为 None）。
/// 每条记录的详情全量渲染；长度控制由 `request_approval` 负责（超限时冻结当前消息、另起一条）。
fn render_log(entries: &[Entry], finished: bool, stopped: bool) -> (String, Option<String>) {
    let mut pending: Option<String> = None;
    let mut lines: Vec<String> = vec!["🔧 审批日志".to_string(), String::new()];
    for (i, e) in entries.iter().enumerate() {
        if let Some(id) = &e.pending_id {
            pending = Some(id.clone());
        }
        let status = match (&e.pending_id, e.decision) {
            (Some(_), _) => "🔧 待审批",
            (None, Some(d)) => decision_label(d),
            (None, None) => "❓",
        };
        let head = format!("{}. {status} `{}`", i + 1, e.tool);
        if e.detail.trim().is_empty() {
            lines.push(head);
        } else {
            let detail = e.detail.replace('\n', "\n   ");
            lines.push(format!("{head}\n   {detail}"));
        }
    }
    if pending.is_some() {
        lines.push(String::new());
        lines.push("是否放行？".to_string());
    }
    if stopped {
        lines.push(String::new());
        lines.push(format!("⛔ 已停止，共 {} 次审批", entries.len()));
    } else if finished {
        lines.push(String::new());
        lines.push(format!("🏁 本轮结束，共 {} 次审批", entries.len()));
    }
    (lines.join("\n"), pending)
}

/// 渲染 detail 时换行会被缩进（多 3 字符），按这个口径计算实际长度
fn effective_len(s: &str) -> usize {
    s.chars().map(|c| usize::from(c == '\n') + 1).sum()
}

/// 单条日志消息能容纳的 detail 长度（≈ 4000）：
/// 用 1 字符占位量出固定开销（标题、状态行、缩进前缀、「是否放行？」），再用 4096 减掉
fn detail_budget(tool: &str) -> usize {
    let overhead = render_log(
        &[Entry {
            tool: tool.to_string(),
            detail: "x".to_string(),
            pending_id: Some(String::new()),
            decision: None,
        }],
        false,
        false,
    )
    .0
    .chars()
    .count()
        - 1;
    MAX_MSG_LEN.saturating_sub(overhead)
}

/// 把记录的 detail 按「单条消息能装下」的长度分块，内容一个字符不丢。
/// 单块时直接返回原样；多块时前几块作为续发消息，最后一块进日志消息带审批按钮。
fn split_detail(detail: &str, budget: usize) -> Vec<String> {
    if effective_len(detail) <= budget {
        return vec![detail.to_string()];
    }
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    for c in detail.chars() {
        let w = usize::from(c == '\n') + 1;
        if used + w > budget {
            chunks.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(c);
        used += w;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// 停止按钮的回调数据（chat 从回调消息本身取）
pub const STOP_CALLBACK: &str = "stop:0";

/// 按钮键盘：有待审批项则带「同意 / 拒绝」+「🛑 停止」，空键盘 = 摘掉按钮
fn keyboard_for(pending_id: Option<&str>) -> InlineKeyboardMarkup {
    match pending_id {
        Some(id) => InlineKeyboardMarkup {
            inline_keyboard: vec![
                vec![
                    InlineKeyboardButton::callback("✅ 同意", format!("approve:{id}")),
                    InlineKeyboardButton::callback("❌ 拒绝", format!("deny:{id}")),
                ],
                vec![InlineKeyboardButton::callback("🛑 停止", STOP_CALLBACK)],
            ],
        },
        None => InlineKeyboardMarkup {
            inline_keyboard: vec![],
        },
    }
}

/// 只带停止按钮的键盘：挂到「🤔 思考中…」占位消息上，模型生成阶段也能停
pub fn stop_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([[InlineKeyboardButton::callback("🛑 停止", STOP_CALLBACK)]])
}

/// 按钮点击的处理结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// 已标记对应记录并更新了日志消息
    Resolved,
    /// 该 chat 有日志但找不到对应审批项（如重复点击），消息已是正确状态
    Handled,
    /// 该 chat 没有日志（如上次进程遗留的旧按钮）
    NoLog,
}

/// 全局审批管理器（可 Clone，内部是 Arc）。
/// `logs` 锁覆盖「渲染 + 编辑消息」全过程，串行化同一进程的日志编辑，避免并发写同一条消息。
#[derive(Clone, Default)]
pub struct ApprovalManager {
    next_id: Arc<AtomicU64>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Verdict>>>>,
    /// 每个 chat 的审批日志（合并消息）
    logs: Arc<Mutex<HashMap<ChatId, ChatLog>>>,
    /// 停止标志：用户点「🛑 停止」后置位；hook 在下一次工具 dispatch 时返回 stop 取消本轮
    stopped: Arc<Mutex<HashMap<ChatId, bool>>>,
}

impl ApprovalManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个待审批项，返回审批 id 和等待用户决定的 receiver。
    pub async fn register(&self) -> (String, oneshot::Receiver<Verdict>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = oneshot::channel::<Verdict>();
        self.pending.lock().await.insert(id.clone(), tx);
        (id, rx)
    }

    /// 超时等场景下把待审批项摘掉，避免迟到的点击误报「已同意」。
    pub async fn expire(&self, id: &str) {
        self.pending.lock().await.remove(id);
    }

    /// 用户点击按钮：标记对应记录并更新日志消息（按钮跟随剩余待审批项）。
    pub async fn resolve(
        &self,
        bot: &Bot,
        chat_id: ChatId,
        id: &str,
        approve: bool,
    ) -> ResolveOutcome {
        let mut logs = self.logs.lock().await;
        let Some(log) = logs.get_mut(&chat_id) else {
            return ResolveOutcome::NoLog;
        };
        let Some(entry) = log
            .entries
            .iter_mut()
            .find(|e| e.pending_id.as_deref() == Some(id))
        else {
            return ResolveOutcome::Handled;
        };
        entry.pending_id = None;
        entry.decision = Some(if approve {
            Decision::Approved
        } else {
            Decision::Denied
        });
        // 通过 oneshot 把决定传给等待中的工具，并摘掉待审批项防重复点击。
        // send 失败只可能是超时竞态（rx 已丢），记录已标记，展示仍正确
        let _ = self.pending.lock().await.remove(id).is_some_and(|tx| {
            tx.send(if approve {
                Verdict::Approved
            } else {
                Verdict::Denied
            })
            .is_ok()
        });
        let (text, pending) = render_log(&log.entries, log.finished, log.stopped);
        let _ = edit_md(
            bot.edit_message_text(chat_id, log.message_id, text)
                .reply_markup(keyboard_for(pending.as_deref())),
        )
        .await;
        ResolveOutcome::Resolved
    }

    /// 本轮结束：给日志消息追加「🏁 本轮结束」尾注；无审批记录的 chat 不做任何事。
    /// 已停止的轮次不覆盖（「⛔ 已停止」尾注已就位）。
    pub async fn finish_run(&self, bot: &Bot, chat_id: ChatId) {
        let mut logs = self.logs.lock().await;
        let Some(log) = logs.get_mut(&chat_id) else {
            return;
        };
        if log.entries.is_empty() || log.finished || log.stopped {
            return;
        }
        log.finished = true;
        let (text, pending) = render_log(&log.entries, log.finished, log.stopped);
        let _ = edit_md(
            bot.edit_message_text(chat_id, log.message_id, text)
                .reply_markup(keyboard_for(pending.as_deref())),
        )
        .await;
    }

    /// 该 chat 是否已被用户按下停止按钮
    pub async fn stop_requested(&self, chat_id: ChatId) -> bool {
        self.stopped.lock().await.contains_key(&chat_id)
    }

    /// 清除停止标志（每轮开始时调用；停止只影响正在进行的那一轮）
    pub async fn clear_stopped(&self, chat_id: ChatId) {
        self.stopped.lock().await.remove(&chat_id);
    }

    /// 停止按钮：置位停止标志；若有待审批项，以 Stopped 唤醒等待方
    /// （hook 收到后返回 stop，立即取消本轮 run）；
    /// 没有待审批项（模型还在生成）时只置标志——hook 会在下一次工具 dispatch 时终止 run。
    pub async fn stop(&self, bot: &Bot, chat_id: ChatId) {
        // 先拿日志锁、再置停止标志，与 request_approval 的加锁顺序保持一致（防死锁）
        let mut logs = self.logs.lock().await;
        self.stopped.lock().await.insert(chat_id, true);
        let Some(log) = logs.get_mut(&chat_id) else {
            return;
        };
        // 日志还是上一轮的：先复位，避免把旧日志消息改成「已停止」
        if log.finished || log.stopped {
            log.entries.clear();
            log.message_id = MessageId(0);
            log.finished = false;
            log.stopped = false;
        }
        for e in log.entries.iter_mut() {
            if let Some(id) = e.pending_id.take() {
                e.decision = Some(Decision::Stopped);
                let _ = self
                    .pending
                    .lock()
                    .await
                    .remove(&id)
                    .is_some_and(|tx| tx.send(Verdict::Stopped).is_ok());
            }
        }
        log.stopped = true;
        if log.message_id.0 != 0 {
            let (text, pending) = render_log(&log.entries, log.finished, true);
            let _ = edit_md(
                bot.edit_message_text(chat_id, log.message_id, text)
                    .reply_markup(keyboard_for(pending.as_deref())),
            )
            .await;
        }
    }
}

/// 把新审批追加到日志消息（新 chat 或上一轮已结束则新发一条）,
/// 阻塞等待用户对最新待审批项的点击。
/// 点「同意」返回 Approved，「拒绝」返回 Denied，超时返回 Timeout，停止按钮返回 Stopped。
pub async fn request_approval(
    bot: &Bot,
    chat_id: ChatId,
    approvals: &ApprovalManager,
    timeout: Duration,
    tool: &str,
    detail: &str,
) -> Result<Verdict, String> {
    // 已停止（点击发生在上一条 dispatch 的标志检查之后）：不登记审批、不动卡片
    if approvals.stop_requested(chat_id).await {
        return Ok(Verdict::Stopped);
    }
    let (id, rx) = approvals.register().await;
    tracing::info!(
        "审批请求： chat={} tool={} detail={:?}",
        chat_id,
        tool,
        detail
    );

    // 追加新的待审批记录并发出/更新日志消息（追加后超 4096 则冻结旧消息、另起一条）。
    // 若还有未决定的旧记录（并行工具调用），按「被取代」处理并自动拒绝，免得 agent 卡住等超时
    {
        let mut logs = approvals.logs.lock().await;
        // 竞态窗口：点停止可能刚在函数开头的标志检查之后发生（并行工具调用时尤其常见）。
        // 在日志锁下再确认一次：已停止就不登记新条目、不重绘卡片，否则按钮会重新出现
        if approvals.stopped.lock().await.contains_key(&chat_id) {
            drop(logs);
            // 摘掉刚登记的待审批项，避免 sender 泄漏在 pending 表里
            approvals.expire(&id).await;
            return Ok(Verdict::Stopped);
        }
        let log = logs.entry(chat_id).or_insert_with(ChatLog::new);
        // 上一轮已收尾（含已停止）：新一轮从一条新的日志消息开始
        if log.finished || log.stopped {
            log.entries.clear();
            log.message_id = MessageId(0);
            log.finished = false;
            log.stopped = false;
        }
        for e in log.entries.iter_mut() {
            if let Some(old_id) = e.pending_id.take() {
                e.decision = Some(Decision::Superseded);
                if let Some(tx) = approvals.pending.lock().await.remove(&old_id) {
                    tracing::info!("旧审批被新审批取代，自动按拒绝处理： {old_id}");
                    let _ = tx.send(Verdict::Denied);
                }
            }
        }
        // 按「单条消息能装下」的长度分块（≈ 4000 字符/块）；
        // 多块记录独占一组消息：前几块作为续发消息，最后一块进日志消息带审批按钮
        let chunks = split_detail(detail, detail_budget(tool));
        let probe = Entry {
            tool: tool.to_string(),
            detail: chunks.last().cloned().unwrap_or_default(),
            pending_id: Some(id.clone()),
            decision: None,
        };
        let needs_new_message = chunks.len() > 1
            || (log.message_id.0 != 0 && !log.entries.is_empty() && {
                let combined: Vec<Entry> = log
                    .entries
                    .iter()
                    .cloned()
                    .chain(std::iter::once(probe.clone()))
                    .collect();
                render_log(&combined, false, false).0.chars().count() > MAX_MSG_LEN
            });
        if needs_new_message {
            // 冻结当前消息：此刻旧记录已全部决定（待审批的已按「被取代」拒绝），摘掉按钮即可
            if log.message_id.0 != 0 && !log.entries.is_empty() {
                let (frozen_text, _) = render_log(&log.entries, false, false);
                if let Err(e) = edit_md(
                    bot.edit_message_text(chat_id, log.message_id, frozen_text)
                        .reply_markup(keyboard_for(None)),
                )
                .await
                {
                    tracing::warn!("编辑被冻结的审批日志消息失败： {e}");
                }
            }
            log.entries.clear();
            log.message_id = MessageId(0);
            // 续发前面的分块，把完整内容展示给用户
            let total = chunks.len();
            for (i, chunk) in chunks[..total - 1].iter().enumerate() {
                let text = format!(
                    "🔧 审批日志（第 {}/{} 段）\n\n{}",
                    i + 1,
                    total,
                    chunk.replace('\n', "\n   ")
                );
                if let Err(e) = send_md(bot.send_message(chat_id, text)).await {
                    return Err(e.to_string());
                }
            }
        }
        let entry = Entry {
            tool: tool.to_string(),
            detail: chunks.last().cloned().unwrap_or_default(),
            pending_id: Some(id.clone()),
            decision: None,
        };
        log.entries.push(entry);
        let (text, _) = render_log(&log.entries, log.finished, log.stopped);
        let kb = keyboard_for(Some(&id));
        let sent = if log.message_id.0 == 0 {
            send_md(bot.send_message(chat_id, text).reply_markup(kb)).await
        } else {
            match edit_md(
                bot.edit_message_text(chat_id, log.message_id, text.clone())
                    .reply_markup(kb.clone()),
            )
            .await
            {
                Ok(m) => Ok(m),
                // 旧消息编辑不了（如被用户删除）就重新发一条日志消息
                Err(e) => {
                    tracing::warn!("编辑审批日志消息失败，改发新消息： {e}");
                    send_md(bot.send_message(chat_id, text).reply_markup(kb)).await
                }
            }
        };
        match sent {
            Ok(m) => log.message_id = m.id,
            Err(e) => return Err(e.to_string()),
        }
    }

    // 超时或 rx 被 drop（sender 没了）都按拒绝处理
    let verdict = match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => Verdict::Denied,
        Err(_) => {
            tracing::warn!(
                "审批超时（{}s），按拒绝处理： chat={} tool={}",
                timeout.as_secs(),
                chat_id,
                tool
            );
            // 把记录标记为超时并更新日志消息（无其他待审批项则摘按钮）
            {
                let mut logs = approvals.logs.lock().await;
                if let Some(log) = logs.get_mut(&chat_id) {
                    if let Some(e) = log
                        .entries
                        .iter_mut()
                        .find(|e| e.pending_id.as_deref() == Some(id.as_str()))
                    {
                        e.pending_id = None;
                        e.decision = Some(Decision::Timeout);
                    }
                    let (text, pending) = render_log(&log.entries, log.finished, log.stopped);
                    let _ = edit_md(
                        bot.edit_message_text(chat_id, log.message_id, text)
                            .reply_markup(keyboard_for(pending.as_deref())),
                    )
                    .await;
                }
            }
            // 摘掉待审批项，防止迟到的点击命中已超时的审批
            approvals.expire(&id).await;
            Verdict::Timeout
        }
    };
    if !matches!(verdict, Verdict::Approved) {
        tracing::info!(
            "审批未放行（verdict={verdict:?}）： chat={} tool={}",
            chat_id,
            tool
        );
    }
    Ok(verdict)
}

/// 审批钩子（rig `AgentHook`）：每个工具**体**执行前（dispatch 边界）触发，统一做 Telegram 按钮审批。
/// 同意 → `Proceed`（执行工具体）；拒绝/超时 → `Skip`（工具体不执行，理由原样喂回模型）；
/// 审批消息都发不出去 → `Stop` 结束本轮（用户没看到审批卡，继续跑没意义）。
/// 审批是「run 级策略」，工具本身不需要知道它的存在。
#[derive(Clone)]
pub struct ApprovalHook {
    bot: Bot,
    chat_id: ChatId,
    approvals: ApprovalManager,
    timeout: Duration,
}

impl ApprovalHook {
    pub fn new(bot: Bot, chat_id: ChatId, approvals: ApprovalManager, timeout: Duration) -> Self {
        Self {
            bot,
            chat_id,
            approvals,
            timeout,
        }
    }
}

/// 停止原因（会进入 PromptError::Cancelled 的 reason）
const STOP_REASON: &str = "用户按下了停止按钮";

impl AgentHook for ApprovalHook {
    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        // 非工具调用（补全等 dispatch）不审批，直接放行
        let Some(tool_name) = event.tool_name() else {
            return DispatchAction::proceed();
        };
        // 用户已按「🛑 停止」：本次工具不执行，且 stop() 直接取消整个 run
        // （rig 按 Cancelled 拒绝处理，agent 循环立即终止，模型无法继续调工具）
        if self.approvals.stop_requested(self.chat_id).await {
            tracing::info!(
                "停止标志已置位，取消本轮 run： chat={} tool={}",
                self.chat_id,
                tool_name
            );
            return DispatchAction::stop(STOP_REASON);
        }
        let args: Value = event
            .tool_args()
            .and_then(|a| serde_json::from_str(a).ok())
            .unwrap_or(Value::Null);
        let detail = describe_detail(tool_name, &args).await;
        match request_approval(
            &self.bot,
            self.chat_id,
            &self.approvals,
            self.timeout,
            tool_name,
            &detail,
        )
        .await
        {
            Ok(Verdict::Stopped) => DispatchAction::stop(STOP_REASON),
            // 拿到了决定（同意/超时），但等待期间用户已按停止（竞态）：同样终止
            Ok(_) if self.approvals.stop_requested(self.chat_id).await => {
                DispatchAction::stop(STOP_REASON)
            }
            Ok(Verdict::Approved) => DispatchAction::proceed(),
            Ok(_) => {
                let target = describe_target(tool_name, &args);
                tracing::info!("{target} 被用户拒绝");
                DispatchAction::skip(format!(
                    "用户明确拒绝了本次调用：{target}。这不是工具报错——不要重试同一操作或换参数再试，直接回复用户并询问拒绝原因。"
                ))
            }
            Err(e) => {
                tracing::error!("审批请求发送失败： {e}");
                DispatchAction::stop(format!("审批请求发送失败： {e}"))
            }
        }
    }
}

/// 审批卡片内容：按工具名把参数 JSON 渲染成人类可读的详情。
async fn describe_detail(tool_name: &str, args: &Value) -> String {
    match tool_name {
        "bash" => args
            .get("command")
            .and_then(Value::as_str)
            .map(|c| format!("执行命令：`{c}`"))
            .unwrap_or_else(|| fallback_detail(tool_name, args)),
        "read" => match args.get("path").and_then(Value::as_str) {
            Some(p) => {
                let offset = args
                    .get("offset")
                    .and_then(Value::as_u64)
                    .map(|o| o as usize)
                    .unwrap_or(1);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .filter(|l| *l > 0)
                    .map(|l| l as usize)
                    .unwrap_or(DEFAULT_READ_LIMIT);
                format!("读取文件：`{p}`（offset={offset}，limit={limit}）")
            }
            None => fallback_detail(tool_name, args),
        },
        "write" => match (
            args.get("path").and_then(Value::as_str),
            args.get("content").and_then(Value::as_str),
        ) {
            (Some(p), Some(c)) => format!(
                "写文件：`{p}`（{} 字节）\n{}",
                human_size(c.len() as u64),
                preview(c, 100)
            ),
            _ => fallback_detail(tool_name, args),
        },
        "edit" => edit_detail(args).await,
        "vision" => match args.get("path").and_then(Value::as_str) {
            Some(p) => {
                let size_note = tokio::fs::metadata(p)
                    .await
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| format!("（{}）", human_size(m.len())))
                    .unwrap_or_default();
                format!("看图：`{p}`{size_note}")
            }
            None => fallback_detail(tool_name, args),
        },
        other => fallback_detail(other, args),
    }
}

/// edit 审批卡片：能读到文件就先算好 diff（改动行数 + 每条编辑的预览），
/// 读不到/应用失败则只展示文件路径和编辑条数。
async fn edit_detail(args: &Value) -> String {
    let Ok(a) = serde_json::from_value::<EditArgs>(args.clone()) else {
        return fallback_detail("edit", args);
    };
    let mut lines = vec![format!("编辑文件：`{}`（{} 处改动", a.path, a.edits.len())];
    if let Ok(raw) = tokio::fs::read_to_string(&a.path).await {
        let (_bom, content) = edit_algo::split_bom(&raw);
        let normalized = edit_algo::normalize_to_lf(content);
        let data: Vec<EditData> = a
            .edits
            .iter()
            .map(|e| EditData {
                old_text: e.old_text.clone(),
                new_text: e.new_text.clone(),
            })
            .collect();
        if let Ok(applied) = edit_algo::apply_edits(&normalized, &data, &a.path) {
            let (diff, _) = edit_algo::generate_diff_string(&applied.base, &applied.new);
            let added = diff.lines().filter(|l| l.starts_with('+')).count();
            let removed = diff.lines().filter(|l| l.starts_with('-')).count();
            lines[0].push_str(&format!("，+{added}/-{removed} 行）"));
            for (i, e) in a.edits.iter().enumerate() {
                lines.push(format!(
                    "[{}] {} → {}",
                    i + 1,
                    preview(&e.old_text, 100),
                    preview(&e.new_text, 100)
                ));
            }
            return lines.join("\n");
        }
    }
    lines[0].push('）');
    lines.join("\n")
}

/// 参数缺失/解析失败时的兜底详情：直接把原始参数 JSON 展示出来。
fn fallback_detail(tool_name: &str, args: &Value) -> String {
    if args.is_null() {
        format!("调用工具 {tool_name}")
    } else {
        format!("调用工具 {tool_name}：{args}")
    }
}

/// 拒绝反馈里用的调用目标描述（与审批卡片的措辞一致）。
fn describe_target(tool_name: &str, args: &Value) -> String {
    match tool_name {
        "bash" => args
            .get("command")
            .and_then(Value::as_str)
            .map(|c| format!("执行命令 `{c}`"))
            .unwrap_or_else(|| "这次 bash 调用".into()),
        "read" => args
            .get("path")
            .and_then(Value::as_str)
            .map(|p| format!("读取文件 `{p}`"))
            .unwrap_or_else(|| "这次 read 调用".into()),
        "write" => args
            .get("path")
            .and_then(Value::as_str)
            .map(|p| format!("写文件 `{p}`"))
            .unwrap_or_else(|| "这次 write 调用".into()),
        "edit" => args
            .get("path")
            .and_then(Value::as_str)
            .map(|p| format!("编辑文件 `{p}`"))
            .unwrap_or_else(|| "这次 edit 调用".into()),
        "vision" => args
            .get("path")
            .and_then(Value::as_str)
            .map(|p| format!("看图 `{p}`"))
            .unwrap_or_else(|| "这次 vision 调用".into()),
        other => format!("调用工具 {other}"),
    }
}

/// 从日志消息原文里提取记录内容：去掉开头的 🔧 和「是否放行？」之后的行。
/// 仅用于进程重启后旧按钮点击的兜底展示。
pub fn approval_body(original: &str) -> String {
    original
        .strip_prefix("🔧 ")
        .unwrap_or(original)
        .lines()
        .take_while(|line| !line.trim().starts_with("是否放行？"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decided(tool: &str, detail: &str) -> Entry {
        Entry {
            tool: tool.into(),
            detail: detail.into(),
            pending_id: None,
            decision: Some(Decision::Approved),
        }
    }

    /// 点击按钮后必须通过 oneshot 把决定传给等待方，
    /// 不能只从 pending 表里删掉 sender（那样 rx 会按「拒绝」处理）
    #[tokio::test]
    async fn resolve_wakes_waiter_with_decision() {
        let mgr = ApprovalManager::new();
        let (id, rx) = mgr.register().await;
        {
            let mut logs = mgr.logs.lock().await;
            let log = logs.entry(ChatId(1)).or_insert_with(ChatLog::new);
            log.entries.push(Entry {
                tool: "bash".into(),
                detail: String::new(),
                pending_id: Some(id.clone()),
                decision: None,
            });
        }
        // 指向本地不存在的端口：测试里不关心消息编辑是否成功，只求快速失败
        let bot = Bot::new("123:TEST").set_api_url("http://127.0.0.1:1/".parse().unwrap());
        let outcome = mgr.resolve(&bot, ChatId(1), &id, true).await;
        assert_eq!(outcome, ResolveOutcome::Resolved);
        assert_eq!(rx.await, Ok(Verdict::Approved));
    }

    #[test]
    fn render_shows_history_and_pending_buttons() {
        let mut entries = vec![decided("bash", "执行命令：`git status`")];
        entries.push(Entry {
            tool: "bash".into(),
            detail: "执行命令：`npm install`".into(),
            pending_id: Some("7".into()),
            decision: None,
        });
        let (text, pending) = render_log(&entries, false, false);
        assert_eq!(pending.as_deref(), Some("7"));
        assert!(text.starts_with("🔧 审批日志"));
        assert!(text.contains("1. ✅ `bash`"));
        assert!(text.contains("2. 🔧 待审批 `bash`"));
        assert!(text.ends_with("是否放行？"));
        assert!(!text.contains("🏁"));
    }

    #[test]
    fn render_finished_appends_footer_and_drops_prompt() {
        let entries = vec![decided("bash", "git status")];
        let (text, pending) = render_log(&entries, true, false);
        assert!(pending.is_none());
        assert!(text.contains("🏁 本轮结束，共 1 次审批"));
        assert!(!text.contains("是否放行？"));
    }

    #[test]
    fn render_stopped_shows_stop_footer() {
        let entries = vec![Entry {
            tool: "bash".into(),
            detail: "git status".into(),
            pending_id: None,
            decision: Some(Decision::Stopped),
        }];
        let (text, pending) = render_log(&entries, false, true);
        assert!(pending.is_none());
        assert!(text.contains("⛔ 已停止，共 1 次审批"));
        assert!(!text.contains("🏁"));
    }

    #[tokio::test]
    async fn describe_detail_renders_known_tools() {
        let bash = json!({ "command": "git status" });
        assert_eq!(
            describe_detail("bash", &bash).await,
            "执行命令：`git status`"
        );

        let read = json!({ "path": "/tmp/a.txt", "offset": 5 });
        assert_eq!(
            describe_detail("read", &read).await,
            format!("读取文件：`/tmp/a.txt`（offset=5，limit={DEFAULT_READ_LIMIT}）")
        );

        let write = json!({ "path": "/tmp/a.txt", "content": "hello\n" });
        let detail = describe_detail("write", &write).await;
        // human_size 会渲染成 `6B`，与原有审批卡片的措辞保持一致
        assert!(detail.starts_with("写文件：`/tmp/a.txt`（6B 字节）\nhello"));

        // 未注册的工具走兜底：展示原始参数
        let other = json!({ "x": 1 });
        assert_eq!(
            describe_detail("mystery", &other).await,
            "调用工具 mystery：{\"x\":1}"
        );
        assert_eq!(
            describe_detail("mystery", &Value::Null).await,
            "调用工具 mystery"
        );
    }

    #[tokio::test]
    async fn describe_detail_edit_shows_diff_and_falls_back_without_file() {
        // 能读到文件：带上改动行数和每条编辑的预览
        let dir = std::env::temp_dir()
            .join("agent-ying")
            .join(format!("ying-hook-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("a.txt");
        tokio::fs::write(&path, "foo\nbar\n").await.unwrap();
        let p = path.to_str().unwrap();
        let args = json!({
            "path": p,
            "edits": [{ "oldText": "foo", "newText": "baz" }]
        });
        let detail = describe_detail("edit", &args).await;
        assert!(
            detail.starts_with(format!("编辑文件：`{p}`（1 处改动，+1/-1 行）").as_str()),
            "detail: {detail}"
        );
        assert!(detail.contains("[1] foo → baz"), "detail: {detail}");

        // 文件不存在：退化为只展示路径和编辑条数
        let args = json!({
            "path": "/nonexistent/never.txt",
            "edits": [{ "oldText": "a", "newText": "b" }]
        });
        assert_eq!(
            describe_detail("edit", &args).await,
            "编辑文件：`/nonexistent/never.txt`（1 处改动）"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn describe_target_matches_card_wording() {
        assert_eq!(
            describe_target("bash", &json!({ "command": "ls" })),
            "执行命令 `ls`"
        );
        assert_eq!(
            describe_target("edit", &json!({ "path": "/a" })),
            "编辑文件 `/a`"
        );
        assert_eq!(describe_target("bash", &Value::Null), "这次 bash 调用");
        assert_eq!(describe_target("mystery", &Value::Null), "调用工具 mystery");
    }

    #[test]
    fn render_keeps_full_details() {
        // 记录内容全量渲染，不再省略或丢弃
        let entries = vec![decided("bash", &format!("cmd-0\n{}", "x".repeat(5000)))];
        let (text, pending) = render_log(&entries, false, false);
        assert!(pending.is_none());
        assert!(text.contains("cmd-0"));
        assert!(text.contains(&"x".repeat(5000)));
    }

    #[test]
    fn split_detail_chunks_huge_records_without_losing_content() {
        let budget = detail_budget("bash");
        // 预算应接近 4000 且小于单条消息上限
        assert!((3800..MAX_MSG_LEN).contains(&budget), "budget={budget}");

        // 未超限时不分块、原样保留
        let small = "ls -la";
        assert_eq!(split_detail(small, budget), vec![small.to_string()]);

        // 单条记录超出 4096 时按预算分块，内容一个字符不丢，
        // 且每块渲染出的消息都能完整发出去
        let huge: String = "x".repeat(budget * 3 + 100);
        let chunks = split_detail(&huge, budget);
        assert!(chunks.len() >= 3, "chunks={}", chunks.len());
        assert_eq!(chunks.join(""), huge);
        for chunk in &chunks {
            let entry = Entry {
                tool: "bash".into(),
                detail: chunk.clone(),
                pending_id: Some("1".into()),
                decision: None,
            };
            let (text, _) = render_log(&[entry], false, false);
            assert!(
                text.chars().count() <= MAX_MSG_LEN,
                "块渲染结果 {} 字，超出上限",
                text.chars().count()
            );
        }
    }
}
