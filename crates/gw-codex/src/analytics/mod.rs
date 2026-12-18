//! 替真 Codex 客户端补发的使用统计(`codex/analytics-events/events`)，默认关闭。
//!
//! - [`facts`]:从请求里取本轮信息,随流式转发记下每次采样的结果;
//! - [`turns`]:按轮累计,一轮结束交出 [`TurnRecord`](真 Codex 一轮只发一条 turn 事件);
//! - [`events`]:两种事件的结构体(字段与顺序同真 Codex 0.177.3);
//! - [`build`]:按真 Codex 的取值规则组装事件;[`catalog`]:内置模型目录的默认值。
//!
//! 取值优先级:请求 turn-metadata / 请求体自己声明的值(与发往上游的报文一致)> 交互版
//! `codex-tui` 默认配置下的值。只对真 Codex 形态的请求发,见 [`facts::RequestFacts::from_body`]。

pub mod build;
pub mod catalog;
pub mod events;
pub mod facts;
pub mod turns;

pub use build::{build_thread_initialized, build_turn_event, thread_created_at_secs};
pub use facts::{RequestFacts, SamplingEnd, SamplingObservation, ToolCall};
pub use turns::{TurnRecord, TurnStatus, TurnTracker};
