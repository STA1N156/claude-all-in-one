use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use super::{DeferredResource, KiroSystemMode, ToolRestorer};
use crate::converter::ConvertWire;
use crate::kiro_types::conversation::{
    AssistantMessage, CurrentMessage, HistoryAssistantMessage, HistoryUserMessage, Message,
    UserInputMessageContext, UserMessage,
};
use crate::kiro_types::tool::{ToolResult, ToolUseEntry};

pub type TurnAnchor = [u8; 32];

const MAX_INDEPENDENT_REPLAYS: usize = 256;
const MAX_MIXED_REPLAYS: usize = 256;

#[derive(Debug, Clone)]
pub struct IndependentReplay {
    pub user_index: usize,
    pub anchor: TurnAnchor,
    pub assistant: HistoryAssistantMessage,
    pub results: Vec<ToolResult>,
    pub model_id: String,
    pub origin: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MixedReplay {
    pub client_tool_use_id: String,
    pub ordered_uses: Vec<ToolUseEntry>,
    pub server_use_ids: HashSet<String>,
    pub results: Vec<ToolResult>,
}

#[derive(Default, Clone)]
struct SessionReplay {
    independent: Vec<IndependentReplay>,
    mixed: Vec<MixedReplay>,
}

struct SessionEntry {
    replay: SessionReplay,
    last_access: u64,
}

#[derive(Default)]
struct ReplayStore {
    entries: HashMap<String, SessionEntry>,
    tick: u64,
}

fn store() -> &'static Mutex<ReplayStore> {
    static STORE: OnceLock<Mutex<ReplayStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(ReplayStore::default()))
}

fn key(mode: KiroSystemMode, conversation_id: &str, wire: Option<ConvertWire>) -> String {
    if mode.is_cli_api_key() {
        let protocol = match wire {
            Some(ConvertWire::Responses) => "responses",
            Some(ConvertWire::KiroRuntime) => "generate",
            _ => "legacy",
        };
        format!("{}:{protocol}:{conversation_id}", mode.as_str())
    } else {
        format!("{}:{conversation_id}", mode.as_str())
    }
}

fn next_tick(store: &mut ReplayStore) -> u64 {
    store.tick = store.tick.wrapping_add(1);
    store.tick
}

fn evict_if_needed(store: &mut ReplayStore, key: &str) {
    if store.entries.contains_key(key) || store.entries.len() < 4096 {
        return;
    }
    if let Some(oldest) = store
        .entries
        .iter()
        .min_by_key(|(_, entry)| entry.last_access)
        .map(|(key, _)| key.clone())
    {
        store.entries.remove(&oldest);
    }
}

pub fn record_independent(mode: KiroSystemMode, conversation_id: &str, replay: IndependentReplay) {
    record_independent_inner(mode, conversation_id, None, replay);
}

pub fn record_independent_for_wire(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: ConvertWire,
    replay: IndependentReplay,
) {
    record_independent_inner(mode, conversation_id, Some(wire), replay);
}

fn record_independent_inner(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: Option<ConvertWire>,
    replay: IndependentReplay,
) {
    let key = key(mode, conversation_id, wire);
    let mut store = store().lock();
    evict_if_needed(&mut store, &key);
    let tick = next_tick(&mut store);
    let entry = store.entries.entry(key).or_insert_with(|| SessionEntry {
        replay: SessionReplay::default(),
        last_access: tick,
    });
    entry.last_access = tick;
    let call_ids: Vec<String> = replay
        .assistant
        .assistant_response_message
        .tool_uses
        .as_ref()
        .into_iter()
        .flatten()
        .map(|call| call.tool_use_id.clone())
        .collect();
    if let Some(existing) = entry.replay.independent.iter_mut().find(|item| {
        item.user_index == replay.user_index
            && item.anchor == replay.anchor
            && item
                .assistant
                .assistant_response_message
                .tool_uses
                .as_ref()
                .into_iter()
                .flatten()
                .map(|call| call.tool_use_id.as_str())
                .eq(call_ids.iter().map(String::as_str))
    }) {
        *existing = replay;
    } else {
        if entry.replay.independent.len() >= MAX_INDEPENDENT_REPLAYS {
            entry.replay.independent.remove(0);
        }
        entry.replay.independent.push(replay);
    }
}

pub fn record_mixed(mode: KiroSystemMode, conversation_id: &str, replay: MixedReplay) {
    record_mixed_inner(mode, conversation_id, None, replay);
}

pub fn record_mixed_for_wire(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: ConvertWire,
    replay: MixedReplay,
) {
    record_mixed_inner(mode, conversation_id, Some(wire), replay);
}

fn record_mixed_inner(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: Option<ConvertWire>,
    replay: MixedReplay,
) {
    let key = key(mode, conversation_id, wire);
    let mut store = store().lock();
    evict_if_needed(&mut store, &key);
    let tick = next_tick(&mut store);
    let entry = store.entries.entry(key).or_insert_with(|| SessionEntry {
        replay: SessionReplay::default(),
        last_access: tick,
    });
    entry.last_access = tick;
    if let Some(existing) = entry
        .replay
        .mixed
        .iter_mut()
        .find(|item| item.client_tool_use_id == replay.client_tool_use_id)
    {
        *existing = replay;
    } else {
        if entry.replay.mixed.len() >= MAX_MIXED_REPLAYS {
            entry.replay.mixed.remove(0);
        }
        entry.replay.mixed.push(replay);
    }
}

pub fn anchor_for_parts(content: &str, results: &[ToolResult]) -> TurnAnchor {
    let mut hasher = Sha256::new();
    let content = crate::converter::history::strip_ephemeral_blocks(content);
    hasher.update((content.len() as u64).to_le_bytes());
    hasher.update(content.as_bytes());
    for result in results {
        hasher.update((result.tool_use_id.len() as u64).to_le_bytes());
        hasher.update(result.tool_use_id.as_bytes());
        hasher.update([u8::from(result.is_error)]);
        for block in &result.content {
            if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                let text = crate::converter::history::strip_ephemeral_blocks(text);
                hasher.update((text.len() as u64).to_le_bytes());
                hasher.update(text.as_bytes());
            } else if let Ok(bytes) = serde_json::to_vec(block) {
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
        }
    }
    hasher.finalize().into()
}

pub fn replay(
    mode: KiroSystemMode,
    conversation_id: &str,
    history: &mut Vec<Message>,
    current: &mut CurrentMessage,
    touch: bool,
) {
    replay_inner(mode, conversation_id, None, history, current, touch);
}

pub fn replay_for_wire(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: ConvertWire,
    history: &mut Vec<Message>,
    current: &mut CurrentMessage,
    touch: bool,
) {
    replay_inner(mode, conversation_id, Some(wire), history, current, touch);
}

fn replay_inner(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: Option<ConvertWire>,
    history: &mut Vec<Message>,
    current: &mut CurrentMessage,
    touch: bool,
) {
    let key = key(mode, conversation_id, wire);
    let replay = {
        let mut store = store().lock();
        let tick = touch.then(|| next_tick(&mut store));
        let Some(entry) = store.entries.get_mut(&key) else {
            return;
        };
        if let Some(tick) = tick {
            entry.last_access = tick;
        }
        entry.replay.clone()
    };
    let user_positions: Vec<(usize, TurnAnchor, usize)> = history
        .iter()
        .enumerate()
        .skip(2)
        .filter_map(|(position, message)| {
            let Message::User(user) = message else {
                return None;
            };
            Some((
                position,
                anchor_for_parts(
                    &user.user_input_message.content,
                    &user
                        .user_input_message
                        .user_input_message_context
                        .tool_results,
                ),
            ))
        })
        .enumerate()
        .map(|(user_index, (position, anchor))| (user_index, anchor, position))
        .collect();
    let mut independent: Vec<_> = replay.independent.iter().collect();
    independent.sort_by_key(|item| item.user_index);
    let mut inserted = 0_usize;
    for item in independent {
        let Some((_, _, position)) = user_positions.iter().find(|(user_index, anchor, _)| {
            *user_index == item.user_index && *anchor == item.anchor
        }) else {
            continue;
        };
        let insertion = position + 1 + inserted;
        let mut result_user = HistoryUserMessage {
            user_input_message: UserMessage::new("", &item.model_id).with_context(
                UserInputMessageContext::new().with_tool_results(item.results.clone()),
            ),
        };
        result_user.user_input_message.origin = item.origin.clone();
        history.splice(
            insertion..insertion,
            [
                Message::Assistant(item.assistant.clone()),
                Message::User(result_user),
            ],
        );
        inserted += 2;
    }

    for item in &replay.mixed {
        let Some(index) = history.iter().position(|message| match message {
            Message::Assistant(assistant) => assistant
                .assistant_response_message
                .tool_uses
                .as_ref()
                .is_some_and(|uses| {
                    uses.iter()
                        .any(|call| call.tool_use_id == item.client_tool_use_id)
                }),
            Message::User(_) => false,
        }) else {
            continue;
        };
        let Message::Assistant(assistant) = &mut history[index] else {
            continue;
        };
        let mut existing: HashMap<String, ToolUseEntry> = assistant
            .assistant_response_message
            .tool_uses
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|call| (call.tool_use_id.clone(), call))
            .collect();
        let mut merged = Vec::new();
        for call in &item.ordered_uses {
            if item.server_use_ids.contains(&call.tool_use_id) {
                merged.push(call.clone());
            } else if let Some(existing) = existing.remove(&call.tool_use_id) {
                merged.push(existing);
            }
        }
        merged.extend(existing.into_values());
        assistant.assistant_response_message.tool_uses = Some(merged);

        let mut results_target = history[index + 1..].iter_mut().find_map(|message| {
            let Message::User(user) = message else {
                return None;
            };
            Some(
                &mut user
                    .user_input_message
                    .user_input_message_context
                    .tool_results,
            )
        });
        if results_target.is_none() {
            results_target = Some(
                &mut current
                    .user_input_message
                    .user_input_message_context
                    .tool_results,
            );
        }
        if let Some(target) = results_target {
            for result in &item.results {
                if !target
                    .iter()
                    .any(|existing| existing.tool_use_id == result.tool_use_id)
                {
                    target.push(result.clone());
                }
            }
        }
    }
}

pub fn recover_missing_loads(
    conversation_id: &str,
    history: &mut Vec<Message>,
    resources: &[DeferredResource],
    restorer: &ToolRestorer,
    model_id: &str,
    origin: &str,
) {
    let resources: HashMap<&str, &DeferredResource> = resources
        .iter()
        .map(|resource| (resource.id.as_str(), resource))
        .collect();
    let mut loaded = HashSet::new();
    let mut index = 0;
    while index < history.len() {
        let current_loads: Vec<String> = match &history[index] {
            Message::Assistant(assistant) => assistant
                .assistant_response_message
                .tool_uses
                .as_ref()
                .into_iter()
                .flatten()
                .filter(|call| call.name == "load_resource")
                .filter_map(|call| call.input.get("id")?.as_str().map(str::to_string))
                .collect(),
            Message::User(_) => Vec::new(),
        };
        loaded.extend(current_loads);
        let needed: Vec<String> = match &history[index] {
            Message::Assistant(assistant) => assistant
                .assistant_response_message
                .tool_uses
                .as_ref()
                .into_iter()
                .flatten()
                .filter(|call| call.name == "tool_call")
                .filter_map(|call| call.input.get("tool_id")?.as_str())
                .filter(|id| resources.contains_key(id) && !loaded.contains(*id))
                .map(str::to_string)
                .collect(),
            Message::User(_) => Vec::new(),
        };
        for id in needed {
            if !loaded.insert(id.clone()) {
                continue;
            }
            let client_name = resources
                .get(id.as_str())
                .map(|resource| resource.client_tool_name.as_str())
                .unwrap_or("");
            let call_id = recovery_call_id(conversation_id, &id, client_name);
            let call = ToolUseEntry::new(&call_id, "load_resource")
                .with_input(serde_json::json!({"id": id}));
            let envelope =
                restorer.handle_load_resource(&serde_json::json!({"id": id}).to_string());
            let mut result_user = HistoryUserMessage {
                user_input_message: UserMessage::new("", model_id).with_context(
                    UserInputMessageContext::new()
                        .with_tool_results(vec![ToolResult::success(call_id, envelope)]),
                ),
            };
            result_user.user_input_message.origin = Some(origin.to_string());
            history.splice(
                index..index,
                [
                    Message::Assistant(HistoryAssistantMessage {
                        assistant_response_message: AssistantMessage::new("")
                            .with_tool_uses(vec![call]),
                    }),
                    Message::User(result_user),
                ],
            );
            index += 2;
        }
        index += 1;
    }
}

fn recovery_call_id(conversation_id: &str, resource_id: &str, client_name: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let digest =
        Sha256::digest(format!("{conversation_id}\0{resource_id}\0{client_name}").as_bytes());
    let mut suffix = String::with_capacity(22);
    for byte in &digest[..22] {
        suffix.push(ALPHABET[*byte as usize % ALPHABET.len()] as char);
    }
    format!("toolu_bdrk_01{suffix}")
}

#[cfg(test)]
pub fn clear_conversation(mode: KiroSystemMode, conversation_id: &str) {
    store().lock().entries.remove(&key(mode, conversation_id, None));
}

#[cfg(test)]
pub fn clear_conversation_for_wire(
    mode: KiroSystemMode,
    conversation_id: &str,
    wire: ConvertWire,
) {
    store()
        .lock()
        .entries
        .remove(&key(mode, conversation_id, Some(wire)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_replay(user_index: usize, anchor: TurnAnchor, call_id: &str) -> IndependentReplay {
        IndependentReplay {
            user_index,
            anchor,
            assistant: HistoryAssistantMessage {
                assistant_response_message: AssistantMessage::new("").with_tool_uses(vec![
                    ToolUseEntry::new(call_id, "load_resource")
                        .with_input(serde_json::json!({"id": "tool::local::glob"})),
                ]),
            },
            results: vec![ToolResult::success(call_id, "{}")],
            model_id: "claude-opus-5.5".into(),
            origin: Some("AI_EDITOR".into()),
        }
    }

    fn repeated_history() -> Vec<Message> {
        vec![
            Message::User(HistoryUserMessage::new("system", "claude-opus-5.5")),
            Message::Assistant(HistoryAssistantMessage::new("ack")),
            Message::User(HistoryUserMessage {
                user_input_message: UserMessage::new("继续", "claude-opus-5.5"),
            }),
            Message::Assistant(HistoryAssistantMessage::new("answer")),
            Message::User(HistoryUserMessage {
                user_input_message: UserMessage::new("继续", "claude-opus-5.5"),
            }),
        ]
    }

    #[test]
    fn 重复用户轮按序号回放且重试不重复记录() {
        let conversation = "replay-repeated-user";
        clear_conversation(KiroSystemMode::KiroIde, conversation);
        let anchor = anchor_for_parts("继续", &[]);
        let second = load_replay(1, anchor, "load-second");
        record_independent(KiroSystemMode::KiroIde, conversation, second.clone());
        record_independent(KiroSystemMode::KiroIde, conversation, second);
        let mut history = repeated_history();
        let mut current = CurrentMessage::default();
        replay(
            KiroSystemMode::KiroIde,
            conversation,
            &mut history,
            &mut current,
            false,
        );
        assert_eq!(history.len(), 7);
        let Message::Assistant(second_load) = &history[5] else {
            panic!("第二次用户轮后应为代答 assistant")
        };
        assert_eq!(
            second_load
                .assistant_response_message
                .tool_uses
                .as_ref()
                .unwrap()[0]
                .tool_use_id,
            "load-second"
        );

        record_independent(
            KiroSystemMode::KiroIde,
            conversation,
            load_replay(0, anchor, "load-first"),
        );
        let mut history = repeated_history();
        replay(
            KiroSystemMode::KiroIde,
            conversation,
            &mut history,
            &mut current,
            false,
        );
        let loads: Vec<&HistoryAssistantMessage> = history
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(assistant) => Some(assistant),
                _ => None,
            })
            .filter(|assistant| {
                assistant
                    .assistant_response_message
                    .tool_uses
                    .as_ref()
                    .is_some_and(|uses| uses.iter().any(|call| call.name == "load_resource"))
            })
            .collect();
        assert_eq!(loads.len(), 2);
        assert_eq!(
            loads[0]
                .assistant_response_message
                .tool_uses
                .as_ref()
                .unwrap()[0]
                .tool_use_id,
            "load-first"
        );
        assert_eq!(
            loads[1]
                .assistant_response_message
                .tool_uses
                .as_ref()
                .unwrap()[0]
                .tool_use_id,
            "load-second"
        );
        clear_conversation(KiroSystemMode::KiroIde, conversation);
    }

    #[test]
    fn cli39加载缓存按协议隔离且旧模式键不变() {
        let conversation = "cli39-protocol-cache";
        let mode = KiroSystemMode::KiroCliApiKey;
        clear_conversation_for_wire(mode, conversation, ConvertWire::KiroRuntime);
        clear_conversation_for_wire(mode, conversation, ConvertWire::Responses);
        let anchor = anchor_for_parts("继续", &[]);
        record_independent_for_wire(
            mode,
            conversation,
            ConvertWire::KiroRuntime,
            load_replay(0, anchor, "load-generate"),
        );
        let mut responses_history = repeated_history();
        replay_for_wire(
            mode,
            conversation,
            ConvertWire::Responses,
            &mut responses_history,
            &mut CurrentMessage::default(),
            false,
        );
        assert_eq!(responses_history.len(), 5, "Responses 不读 Generate 的加载记录");
        let mut generate_history = repeated_history();
        replay_for_wire(
            mode,
            conversation,
            ConvertWire::KiroRuntime,
            &mut generate_history,
            &mut CurrentMessage::default(),
            false,
        );
        assert_eq!(generate_history.len(), 7);
        clear_conversation_for_wire(mode, conversation, ConvertWire::KiroRuntime);
        clear_conversation_for_wire(mode, conversation, ConvertWire::Responses);

        let old_conversation = "ide-protocol-key-stays-flat";
        clear_conversation(KiroSystemMode::KiroIde, old_conversation);
        let anchor = anchor_for_parts("继续", &[]);
        record_independent(
            KiroSystemMode::KiroIde,
            old_conversation,
            load_replay(0, anchor, "load-old"),
        );
        let mut old_history = repeated_history();
        replay_for_wire(
            KiroSystemMode::KiroIde,
            old_conversation,
            ConvertWire::Responses,
            &mut old_history,
            &mut CurrentMessage::default(),
            false,
        );
        assert_eq!(old_history.len(), 7, "旧 IDE 的协议无关缓存键保持不变");
        clear_conversation(KiroSystemMode::KiroIde, old_conversation);
    }
}
