//! QuickProvider 的纯文本工具模式（默认模式）。
//!
//! 每一轮都是一条普通 user_message：工具定义随 custom_prompt 下发，工具结果渲染成正文；
//! 模型在正文里写 `<client_tool_call>`，由 StreamConverter 解析成 Anthropic tool_use。
//! 上游从不出现「挂起的工具调用」，所以没有工具超时、挂起连接这些状态。

use gw_core::error::{RequestDelivery, UpstreamError};
use gw_core::provider::{CallCtx, ChatRequest, ChatStream};
use serde_json::Value;
use tokio::time::Instant;

use super::{Phase, QuickProvider, MAX_UNAVAILABLE_TOOL_CALLS};
use crate::media::{select_for_turn, MediaItem, MediaMode};
use crate::models::resolve_model;
use crate::session_map::CanonicalRequest;
use crate::stream::{StreamControl, StreamConverter};
use crate::text_session::plan_text_turn;
use crate::text_tools::{render_tool_prompt, ToolPlan};
use crate::tools::{tool_error_frame, ToolRegistry, UnavailableToolCall};
use crate::transport::{reject_control_event, upstream_event_error};

const DEVICE_TOOL_REFUSAL: &str = "This tool is not connected to the user's environment. Use only the client tools listed in your instructions, by writing <client_tool_call> blocks in your reply.";

/// 客户端自己这一请求的上下文 token 估算（system + messages + tools）。
fn client_context_tokens(body: &Value) -> u64 {
    ["system", "messages", "tools"]
        .iter()
        .filter_map(|key| body.get(*key))
        .map(|value| match value {
            Value::String(text) => gw_core::text_tokens::count_tokens(text),
            other => gw_core::text_tokens::count_tokens(&other.to_string()),
        })
        .sum()
}

impl QuickProvider {
    pub(super) async fn chat_text(
        &self,
        req: ChatRequest,
        ctx: &CallCtx,
    ) -> Result<ChatStream, UpstreamError> {
        let mode = resolve_model(&req.model)?;
        // 按客户端翻译：之后的工具、会话规划都基于整理后的报文（每轮结果稳定）。
        let mut body = req.body.clone();
        let (client, translation, media) = crate::clients::translate_with_media(&mut body);
        if translation != Default::default() {
            tracing::debug!(client = client.as_str(), ?translation, "quick 客户端报文整理");
        }
        let tool_plan = ToolPlan::from_body(&body)?;
        let tool_prompt = render_tool_prompt(&tool_plan.tools, tool_plan.directive.as_deref())?;
        let canonical = CanonicalRequest::parse(&body)?;
        let session_id = if ctx.session_id.is_empty() {
            super::affinity_key(&req)
                .unwrap_or_else(|| format!("quick-once:{}", uuid::Uuid::new_v4()))
        } else {
            ctx.session_id.clone()
        };
        let shared = self.session(&ctx.account.account_id, session_id);
        let mut session = shared.clone().lock_owned().await;
        // 拿到会话锁之后、发包之前现查记忆：排队期间上一轮刚写的记忆也会在这里清掉。
        self.memory.verify_fresh(&ctx.account, &self.config).await?;
        session.last_activity = Instant::now();
        session.connection_idle_since = None;
        Self::notify_maintenance(&session);

        // 上一轮没正常收尾（断流/报错）：服务端历史状态不确定，整段重建。
        let (confirmed, emitted) = if matches!(session.phase, Phase::Ready) {
            (session.confirmed.clone(), session.emitted.clone())
        } else {
            (Vec::new(), None)
        };
        let turn = plan_text_turn(&confirmed, emitted.as_ref(), &canonical, &tool_prompt)?;
        if turn.rebuild {
            self.reset_thread(&mut session).await;
        }
        tracing::info!(
            client = client.as_str(),
            rebuild = turn.rebuild,
            reason = turn.reason,
            tools = tool_plan.tools.len(),
            text_bytes = turn.text.len(),
            prompt_bytes = turn.custom_prompt.as_ref().map_or(0, String::len),
            spills = turn.spills.len(),
            "quick 文本工具模式发送一轮"
        );

        self.ensure_connection(&mut session, &ctx.account).await?;
        let thread_id = session.thread_id.clone();
        let mut attachments = self
            .prepare_attachments(&mut session, &ctx.account, &media, turn.media_from)
            .await?;
        attachments.extend(self.upload_spills(&mut session, &ctx.account, &turn.spills).await?);
        let message = crate::convert::user_message(
            &self.config.validate_account(&ctx.account)?,
            &self.config.app_version,
            &turn.text,
            &thread_id,
            mode,
            crate::convert::thinking_effort(&req.body),
            turn.custom_prompt.as_deref(),
            &attachments,
        );
        let frame_bytes = serde_json::to_vec(&message).map_or(usize::MAX, |bytes| bytes.len());
        if frame_bytes > crate::frame_fit::FRAME_HARD_CAP {
            return Err(UpstreamError::bad_request_visible(format!(
                "Quick 单条消息上限 64KB:本轮整理后仍有 {frame_bytes} 字节,未发送;请缩短上下文或开新会话"
            )));
        }
        session.phase = Phase::Running;
        session
            .connection
            .as_ref()
            .expect("刚建立连接")
            .send_event(&message)
            .await
            .map_err(|error| error.with_delivery(RequestDelivery::Unknown))?;

        let client_model = req.model.clone();
        let current_hashes = canonical.message_hashes.clone();
        let read_timeout = self.config.read_timeout;
        // 账号 `extra.quick_client_usage="upstream"` 时给客户端报上游真实 usage（下游按响应
        // usage 计费、需要真实口径时用）；缺省报客户端自身上下文估算，避免客户端误判上下文已满。
        let client_context_tokens = (ctx.account.extra_str("quick_client_usage") != Some("upstream"))
            .then(|| client_context_tokens(&body));
        let ToolPlan { allowed: allowed_tools, max_calls, .. } = tool_plan;
        let empty_registry = ToolRegistry::default();
        let memory = self.memory.clone();
        let memory_config = self.config.clone();
        let memory_account = ctx.account.clone();
        let stream = async_stream::try_stream! {
            let mut converter = StreamConverter::new(&client_model, mode)
                .with_text_tools(allowed_tools, max_calls);
            if let Some(tokens) = client_context_tokens {
                converter = converter.with_client_context(tokens);
            }
            yield converter.start();
            // 本轮设备工具尝试总数（不分名字：模型常在两个设备工具之间来回试）。
            let mut device_attempts: u8 = 0;
            loop {
                let event = {
                    let connection = session.connection.as_mut().ok_or_else(|| {
                        UpstreamError::network("quick 会话连接在响应前丢失")
                    })?;
                    connection.next_event(read_timeout).await
                };
                let event = match event {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        Self::fail_thread(&mut session).await;
                        Err(UpstreamError::network("quick 在 message_complete 前关闭").with_delivery(RequestDelivery::Submitted))?
                    }
                    Err(error) => {
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                };
                if let Err(error) = reject_control_event(&event) {
                    Self::fail_thread(&mut session).await;
                    Err(error.with_delivery(RequestDelivery::Submitted))?
                }
                if event.get("type").and_then(Value::as_str) == Some("error") {
                    Self::fail_thread(&mut session).await;
                    Err(upstream_event_error(&event).with_delivery(RequestDelivery::Submitted))?
                }
                let effect = match converter.push(&event, &empty_registry) {
                    Ok(effect) => effect,
                    Err(error) => {
                        Self::fail_thread(&mut session).await;
                        Err(error.with_delivery(RequestDelivery::Submitted))?
                    }
                };
                for item in effect.items {
                    yield item;
                }
                match effect.control {
                    Some(StreamControl::UnavailableTool(call)) => {
                        if let Err(error) = Self::refuse_device_tool(&mut session, &mut device_attempts, &call).await {
                            Self::fail_thread(&mut session).await;
                            Err(error.with_delivery(RequestDelivery::Submitted))?
                        }
                    }
                    Some(StreamControl::Complete) => {
                        let dropped = converter.dropped_trailing_bytes();
                        if dropped > 0 {
                            tracing::warn!(dropped, "quick 模型在工具调用块之后继续输出，已丢弃");
                        }
                        let rejected = converter.rejected_tool_calls();
                        if rejected > 0 {
                            tracing::warn!(rejected, "quick 本轮有调用块被拒（坏 JSON/未声明/超长），已按正文下发");
                        }
                        session.confirmed = current_hashes.clone();
                        session.emitted = Some(converter.emitted());
                        memory.schedule_post_turn_cleanup(memory_account.clone(), memory_config.clone());
                        session.phase = Phase::Ready;
                        session.last_activity = Instant::now();
                        session.connection_idle_since = Some(Instant::now());
                        Self::notify_maintenance(&session);
                        break;
                    }
                    // 文本模式不会产生这两类控制。
                    Some(StreamControl::ToolCall(_) | StreamControl::FetchSchemas { .. }) | None => {}
                }
            }
        };
        Ok(Box::pin(stream))
    }

    /// 本轮附件：上传并绑定到当前 thread（同 thread 内同一内容只传一次）。
    async fn prepare_attachments(
        &self,
        session: &mut super::QuickSession,
        account: &gw_core::account::Account,
        media: &[MediaItem],
        from: usize,
    ) -> Result<Vec<Value>, UpstreamError> {
        let (items, dropped) = select_for_turn(media, from);
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if dropped > 0 {
            tracing::warn!(dropped, "quick 本轮附件超过单条上限，较早的只留占位文字");
        }
        let mode = MediaMode::for_account(account);
        let mut out = Vec::with_capacity(items.len());
        for item in &items {
            let attachment = match mode {
                MediaMode::Off => continue,
                MediaMode::Inline => item.inline_attachment(),
                MediaMode::Upload => {
                    if let Some(cached) = session.attachments.get(&item.sha256) {
                        cached.clone()
                    } else {
                        let started = Instant::now();
                        let attachment = crate::media::upload_and_deliver(
                            account,
                            &self.config,
                            &session.thread_id,
                            item,
                        )
                        .await?;
                        tracing::info!(
                            kind = item.kind(),
                            bytes = item.bytes.len(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "quick 附件已上传并绑定会话"
                        );
                        session.attachments.insert(item.sha256.clone(), attachment.clone());
                        attachment
                    }
                }
            };
            out.push(attachment);
        }
        tracing::info!(?mode, count = out.len(), "quick 本轮挂附件");
        Ok(out)
    }

    /// 超出单条上限的文字作为 `.md` 附件上传并绑定当前 thread(同内容只传一次)。
    /// 不看 `quick_media_mode`:这是把消息放下的必要手段,不是可选的媒体。
    async fn upload_spills(
        &self,
        session: &mut super::QuickSession,
        account: &gw_core::account::Account,
        spills: &[crate::frame_fit::SpillFile],
    ) -> Result<Vec<Value>, UpstreamError> {
        let mut out = Vec::with_capacity(spills.len());
        for spill in spills {
            let sha256 = spill.sha256();
            if let Some(cached) = session.attachments.get(&sha256) {
                out.push(cached.clone());
                continue;
            }
            let item = MediaItem {
                message_index: 0,
                sha256: sha256.clone(),
                name: spill.name.clone(),
                mime: "text/markdown".to_owned(),
                is_image: false,
                bytes: std::sync::Arc::new(spill.content.clone().into_bytes()),
            };
            let started = Instant::now();
            let attachment =
                crate::media::upload_and_deliver(account, &self.config, &session.thread_id, &item)
                    .await?;
            tracing::info!(
                name = %spill.name,
                bytes = spill.content.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "quick 超出单条上限的内容已转附件上传"
            );
            session.attachments.insert(sha256, attachment.clone());
            out.push(attachment);
        }
        Ok(out)
    }

    async fn refuse_device_tool(
        session: &mut super::QuickSession,
        attempts: &mut u8,
        call: &UnavailableToolCall,
    ) -> Result<(), UpstreamError> {
        *attempts = attempts.saturating_add(1);
        tracing::info!(tool_name = %call.name, attempts = *attempts, "quick 模型调用设备工具，文本模式回工具错误");
        let connection = session
            .connection
            .as_ref()
            .ok_or_else(|| UpstreamError::network("quick 回设备工具错误时连接已丢失"))?;
        connection
            .send_event(&tool_error_frame(&call.call_id, DEVICE_TOOL_REFUSAL))
            .await?;
        if *attempts > MAX_UNAVAILABLE_TOOL_CALLS {
            return Err(UpstreamError::bad_request_visible(format!(
                "Quick 本轮已 {} 次调用未接入的设备工具，已终止本轮",
                *attempts
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use futures::{SinkExt, StreamExt};
    use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
    use serde_json::{json, Value};
    use tokio_tungstenite::tungstenite::protocol::Message;

    use crate::config::QuickConfig;
    use crate::provider::QuickProvider;

    type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn next_input(ws: &mut Ws) -> Value {
        loop {
            let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else {
                panic!("上行只应收 binary")
            };
            let outer: Value = serde_json::from_slice(&bytes).unwrap();
            let encoded = outer["payload"]["payload"].as_str().unwrap();
            let event: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
            if event["type"] != "ping" {
                return event;
            }
        }
    }

    async fn send(ws: &mut Ws, event: Value) {
        let bytes = crate::codec::encode_raw_output(&event).unwrap();
        ws.send(Message::Binary(bytes.into())).await.unwrap();
    }

    fn sse_events(items: &[StreamItem]) -> Vec<Value> {
        items
            .iter()
            .filter_map(|item| match item {
                StreamItem::Sse(event) => Some(event.data.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn 文本工具两轮闭环且设备工具被拒() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let connect = next_input(&mut ws).await;
            assert_eq!(connect["type"], "session_connect");
            assert!(connect["payload"].get("outpostId").is_none(), "文本模式缺省不声明 outpost");
            assert_eq!(next_input(&mut ws).await["type"], "federate_status");
            send(&mut ws, json!({"type":"connected","payload":{}})).await;
            assert_eq!(next_input(&mut ws).await["type"], "get_settings");
            let first = next_input(&mut ws).await;
            assert_eq!(first["type"], "user_message");
            assert!(first["payload"].get("outpostId").is_none());
            // 模型先去调自带设备工具，网关应回工具错误。
            send(&mut ws, json!({"type":"tool_call","payload":{"tool_call_id":"dev-1","tool_name":"file_matches","arguments":{}}})).await;
            let refusal = next_input(&mut ws).await;
            assert_eq!(refusal["type"], "tool_result");
            assert_eq!(refusal["payload"]["tool_call_id"], "dev-1");
            assert!(refusal["payload"]["error"].as_str().unwrap().contains("client_tool_call"));
            for delta in [
                "我来搜索。<client_tool",
                "_call>\n{\"name\":\"grep\",\"input\":{\"pattern\":\"TODO\"}}\n</client_tool_call>",
                "\n结果：找到 3 处",
            ] {
                send(&mut ws, json!({"type":"text_delta","payload":{"delta":delta}})).await;
            }
            send(&mut ws, json!({"type":"message_complete","payload":{"stop_reason":"end_turn"}})).await;
            let second = next_input(&mut ws).await;
            assert_eq!(second["type"], "user_message");
            send(&mut ws, json!({"type":"text_delta","payload":{"delta":"共 1 处。"}})).await;
            send(&mut ws, json!({"type":"message_complete","payload":{}})).await;
            (first, second)
        });

        let mut account = crate::config::test_account();
        account.extra.insert(
            "test_ws_url".to_owned(),
            Value::String(format!("ws://{address}/streaming/test")),
        );
        let ctx = CallCtx {
            account: Arc::new(account),
            session_id: "text".to_owned(),
            cache_key: "text".to_owned(),
        };
        let provider = QuickProvider::new(QuickConfig::new(reqwest::Client::new()));
        provider.memory.mark_verified(&ctx.account.account_id);
        let tools = json!([{"name":"grep","description":"Search files","input_schema":{"type":"object","properties":{"pattern":{"type":"string"}}}}]);
        let first_messages = json!([{"role":"user","content":"找 TODO"}]);
        let request = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,"system":"SYS","tools":tools,"messages":first_messages
        }));
        let items: Vec<_> = provider.chat(request, &ctx).await.unwrap().collect().await;
        let items: Vec<_> = items.into_iter().map(Result::unwrap).collect();
        let events = sse_events(&items);
        let tool_use = events
            .iter()
            .find(|event| event["content_block"]["type"] == "tool_use")
            .expect("应有 tool_use 块");
        assert_eq!(tool_use["content_block"]["name"], "grep");
        let tool_id = tool_use["content_block"]["id"].as_str().unwrap().to_owned();
        let text: String = events
            .iter()
            .filter_map(|event| event["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "我来搜索。");
        let stop = events
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        assert_eq!(stop["delta"]["stop_reason"], "tool_use");

        let request = ChatRequest::from_anthropic_body(json!({
            "model":"quick-fast","stream":true,"system":"SYS","tools":tools,
            "messages":[
                {"role":"user","content":"找 TODO"},
                {"role":"assistant","content":[
                    {"type":"text","text":"我来搜索。"},
                    {"type":"tool_use","id":tool_id,"name":"grep","input":{"pattern":"TODO"}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":tool_id,"content":"a.rs:3: // TODO"}]}
            ]
        }));
        let items: Vec<_> = provider.chat(request, &ctx).await.unwrap().collect().await;
        let events = sse_events(&items.into_iter().map(Result::unwrap).collect::<Vec<_>>());
        let stop = events
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        assert_eq!(stop["delta"]["stop_reason"], "end_turn");

        let (first, second) = server.await.unwrap();
        let prompt = first["payload"]["custom_prompt"].as_str().unwrap();
        assert!(prompt.starts_with("SYS\n\n# Client tools (text protocol)"));
        assert!(prompt.contains("## grep"));
        assert_eq!(first["payload"]["text"], "找 TODO");
        assert_eq!(first["payload"]["thread_id"], second["payload"]["thread_id"]);
        let text = second["payload"]["text"].as_str().unwrap();
        assert!(text.starts_with("<client_tool_result tool_use_id=\"toolu_"));
        assert!(text.contains("name=\"grep\">\na.rs:3: // TODO\n</client_tool_result>"));
        assert_eq!(second["payload"]["custom_prompt"], first["payload"]["custom_prompt"]);
    }
}
