//! 客户端工具方言 → Kiro 原生工具的双向翻译。
//!
//! IDE 的延迟资源由模型按需加载，网关代答 `load_resource`，下行只暴露客户端工具。

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::anthropic_types::{Message, Tool};
use crate::converter::ConvertWire;
use crate::kiro_types::tool::{
    InputSchema as KiroInputSchema, Tool as KiroTool, ToolSpecification as KiroToolSpecification,
};

use super::{AdapterClient, KiroSystemMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capability {
    Shell,
    Read,
    Write,
    Edit,
    MultiEdit,
    Agent,
    WebFetch,
    WebSearch,
    Grep,
    Glob,
    List,
    Append,
    Skill,
}

impl Capability {
    fn native_name(self) -> Option<&'static str> {
        Some(match self {
            Self::Shell => "execute_bash",
            Self::Read => "read_file",
            Self::Write => "fs_write",
            Self::Edit => "str_replace",
            Self::Agent => "invoke_sub_agent",
            Self::WebFetch => "web_fetch",
            _ => return None,
        })
    }

    fn virtual_name(self) -> &'static str {
        match self {
            Self::Shell => "execute_bash",
            Self::Read => "read_file",
            Self::Write => "write_file",
            Self::Edit | Self::MultiEdit => "edit_file",
            Self::Agent => "sub_agent",
            Self::WebFetch => "web_fetch",
            Self::WebSearch => "web_search",
            Self::Grep => "grep",
            Self::Glob => "glob",
            Self::List => "list_directory",
            Self::Append => "append_file",
            Self::Skill => "skill",
        }
    }
}

#[derive(Debug, Clone)]
struct ToolMapping {
    client_name: String,
    native_name: String,
    capability: Option<Capability>,
    input_schema: HashMap<String, Value>,
    description: String,
    client: AdapterClient,
    deferred: Option<DeferredName>,
}

#[derive(Debug, Clone)]
struct DeferredName {
    id: String,
    server: String,
}

#[derive(Debug, Clone)]
pub struct DeferredResource {
    pub id: String,
    pub server: String,
    pub tool_name: String,
    pub client_tool_name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone)]
pub enum NativeToolAction {
    LoadResource {
        resource_id: String,
    },
    ClientTool {
        client_name: String,
        restored_json: String,
    },
    UnmappedNative {
        reason: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ToolRestorer {
    adapted: bool,
    deferred_v2_exact: bool,
    direct: HashMap<String, ToolMapping>,
    ide_deferred: HashMap<String, ToolMapping>,
    cli_deferred: HashMap<(String, String), ToolMapping>,
    deferred_resources: HashMap<String, DeferredResource>,
}

impl ToolRestorer {
    pub fn is_adapted(&self) -> bool {
        self.adapted
    }

    pub fn contains_native(&self, name: &str) -> bool {
        self.direct.contains_key(name)
            || (!self.ide_deferred.is_empty() && name == "tool_call")
            || (!self.cli_deferred.is_empty() && name == "kiro_powers")
    }

    pub fn handle_load_resource(&self, raw_arguments: &str) -> String {
        let id = serde_json::from_str::<Value>(raw_arguments)
            .ok()
            .and_then(|value| value.get("id")?.as_str().map(str::to_string))
            .unwrap_or_default();
        let envelope = match self.deferred_resources.get(&id) {
            Some(resource) => LoadEnvelope {
                loaded: vec![LoadedResource {
                    tool_id: resource.id.clone(),
                    resource_identity: ResourceIdentity {
                        kind: "mcp",
                        server_name: resource.server.clone(),
                        tool_name: resource.tool_name.clone(),
                    },
                    description: resource.description.clone(),
                    input_schema: resource.input_schema.clone(),
                }],
                not_found: Vec::new(),
                tool_id_format: "resource-v2",
                note: LOAD_NOTE,
            },
            None => LoadEnvelope {
                loaded: Vec::new(),
                not_found: vec![id],
                tool_id_format: "resource-v2",
                note: LOAD_NOTE,
            },
        };
        serde_json::to_string_pretty(&envelope)
            .unwrap_or_else(|_| "{\"loaded\":[],\"not_found\":[]}".into())
    }

    pub fn classify_native_tool(&self, native_name: &str, raw_arguments: &str) -> NativeToolAction {
        if native_name == "load_resource" {
            let resource_id = serde_json::from_str::<Value>(raw_arguments)
                .ok()
                .and_then(|value| value.get("id")?.as_str().map(str::to_string))
                .unwrap_or_default();
            return NativeToolAction::LoadResource { resource_id };
        }
        if let Some(mapping) = self.direct.get(native_name) {
            return NativeToolAction::ClientTool {
                client_name: mapping.client_name.clone(),
                restored_json: self.restore_json(native_name, raw_arguments).1,
            };
        }
        let parsed = serde_json::from_str::<Value>(raw_arguments).ok();
        let mapped = match (native_name, parsed.as_ref()) {
            ("tool_call", Some(input)) => input
                .get("tool_id")
                .and_then(Value::as_str)
                .and_then(|id| self.lookup_ide_deferred(id)),
            ("kiro_powers", Some(input)) => {
                let server = input
                    .get("serverName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tool = input.get("toolName").and_then(Value::as_str).unwrap_or("");
                self.cli_deferred
                    .get(&(server.to_string(), tool.to_string()))
            }
            _ => None,
        };
        if let Some(mapping) = mapped {
            return NativeToolAction::ClientTool {
                client_name: mapping.client_name.clone(),
                restored_json: self.restore_json(native_name, raw_arguments).1,
            };
        }
        let reason = match native_name {
            "tool_call" => {
                let id = parsed
                    .as_ref()
                    .and_then(|input| input.get("tool_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!(
                    "The tool_id '{id}' is not loaded or is not present in the current resource catalogue. Call load_resource with an exact listed ID first, or use an available native tool."
                )
            }
            _ => format!(
                "The native tool '{native_name}' is not available in this client session. Use an available mapped tool or load a declared deferred resource first."
            ),
        };
        NativeToolAction::UnmappedNative { reason }
    }

    /// 下行流式还原入口（返回 `(客户端工具名, 参数 JSON 字符串)`）。
    ///
    /// - 解析失败（如流式截断/畸形 JSON）时记 warn 并**原样回退 `raw`**，绝不下发 `"null"`；
    /// - 对 `tool_call` / `kiro_powers` 自动解包双重编码的 `arguments` 字符串；
    /// - 还原后按客户端 `input_schema` 补跑 `tool_repair::repair_value`；
    /// - 遇到无客户端映射的原生工具（如 `load_resource` / 未声明能力 / 未知 `tool_id`）记 warn。
    pub fn restore_json(&self, native_name: &str, raw: &str) -> (String, String) {
        let parsed: Value = match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(error) => {
                let mapped_name = self
                    .direct
                    .get(native_name)
                    .map(|mapping| mapping.client_name.clone())
                    .unwrap_or_else(|| native_name.to_string());
                tracing::warn!(
                    native_name,
                    client_name = %mapped_name,
                    %error,
                    "适配工具下行参数 JSON 解析失败，原样回退给客户端"
                );
                return (mapped_name, raw.to_string());
            }
        };
        let (client_name, input) = self.restore_value(native_name, parsed);
        let serialized = serde_json::to_string(&input).unwrap_or_else(|_| raw.to_string());
        (client_name, serialized)
    }

    /// 还原客户端工具名与参数（结构化便捷入口，测试与内部复用）。
    pub fn restore(&self, native_name: &str, raw: &str) -> (String, Value) {
        match serde_json::from_str::<Value>(raw) {
            Ok(value) => self.restore_value(native_name, value),
            Err(error) => {
                let mapped_name = self
                    .direct
                    .get(native_name)
                    .map(|mapping| mapping.client_name.clone())
                    .unwrap_or_else(|| native_name.to_string());
                tracing::warn!(
                    native_name,
                    client_name = %mapped_name,
                    %error,
                    "适配工具参数解析失败，返回原串文本避免退化为 null"
                );
                (mapped_name, Value::String(raw.to_string()))
            }
        }
    }

    fn restore_value(&self, native_name: &str, input: Value) -> (String, Value) {
        if let Some(mapping) = self.direct.get(native_name) {
            let mut restored = map_direct_input(mapping, input, Direction::FromNative);
            repair_client_input(&mut restored, mapping);
            return (mapping.client_name.clone(), restored);
        }
        if native_name == "tool_call" {
            let id = input.get("tool_id").and_then(Value::as_str).unwrap_or("");
            if let Some(mapping) = self.lookup_ide_deferred(id) {
                let mut args = unwrap_deferred_arguments(input.get("arguments"));
                repair_client_input(&mut args, mapping);
                return (mapping.client_name.clone(), args);
            }
            if self.adapted {
                tracing::warn!(
                    native_name = "tool_call",
                    tool_id = id,
                    "上游调用了未注册的 tool_call 资源，无法映射到客户端工具"
                );
            }
        } else if native_name == "kiro_powers" {
            let server = input
                .get("serverName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tool = input.get("toolName").and_then(Value::as_str).unwrap_or("");
            if let Some(mapping) = self
                .cli_deferred
                .get(&(server.to_string(), tool.to_string()))
            {
                let mut args = unwrap_deferred_arguments(input.get("arguments"));
                repair_client_input(&mut args, mapping);
                return (mapping.client_name.clone(), args);
            }
            if self.adapted {
                tracing::warn!(
                    native_name = "kiro_powers",
                    server,
                    tool,
                    "上游调用了未注册的 kiro_powers 资源，无法映射到客户端工具"
                );
            }
        } else if self.adapted {
            tracing::warn!(native_name, "适配模式下上游调用了无客户端映射的原生工具");
        }
        (native_name.to_string(), input)
    }

    fn lookup_ide_deferred(&self, id: &str) -> Option<&ToolMapping> {
        if let Some(mapping) = self.ide_deferred.get(id) {
            return Some(mapping);
        }
        if self.deferred_v2_exact || id.is_empty() {
            return None;
        }
        // 兜底：若模型省略了 `tool::server::` 前缀只传末段名，且在已注册延迟资源中唯一命中则还原。
        let tail = id.rsplit("::").next().unwrap_or(id);
        let mut matches = self.ide_deferred.iter().filter(|(registered_id, mapping)| {
            registered_id.eq_ignore_ascii_case(id)
                || registered_id
                    .strip_prefix("tool::")
                    .is_some_and(|stripped| stripped == id)
                || registered_id
                    .rsplit("::")
                    .next()
                    .is_some_and(|registered_tail| registered_tail == tail)
                || mapping.client_name == id
        });
        let first = matches.next().map(|(_, mapping)| mapping)?;
        if matches.next().is_some() {
            return None;
        }
        tracing::debug!(
            tool_id = id,
            client_name = %first.client_name,
            "tool_call 通过唯一后缀兜底命中延迟资源映射"
        );
        Some(first)
    }
}

/// 解包延迟调用的 `arguments` 字段；兼容上游把 `arguments` 双重编码成 JSON 字符串的情形。
fn unwrap_deferred_arguments(raw_args: Option<&Value>) -> Value {
    match raw_args {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::String(text.clone())),
        Some(value) => value.clone(),
        None => Value::Object(Map::new()),
    }
}

/// 按客户端原始 `input_schema` 对还原后的参数补跑 array/object 双重编码解包修复。
fn repair_client_input(value: &mut Value, mapping: &ToolMapping) {
    let fields = crate::tool_repair::array_object_fields(&mapping.input_schema);
    if !fields.is_empty() {
        crate::tool_repair::repair_value(value, &fields);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolFlavor {
    Ide,
    CliApiKey39,
}

impl ToolFlavor {
    fn from_mode(mode: KiroSystemMode) -> Self {
        match mode {
            KiroSystemMode::KiroCliApiKey => Self::CliApiKey39,
            KiroSystemMode::KiroIde => Self::Ide,
        }
    }

    fn deferred_v2(self) -> bool {
        matches!(self, Self::Ide | Self::CliApiKey39)
    }
}

#[derive(Debug, Clone)]
pub struct ToolTranslator {
    client: AdapterClient,
    mappings: Vec<ToolMapping>,
    catalog_names: HashSet<String>,
    #[cfg(test)]
    native_tools: Vec<Tool>,
    native_specs: Vec<KiroTool>,
    explicit_tools: bool,
    restorer: ToolRestorer,
    flavor: ToolFlavor,
}

impl ToolTranslator {
    pub fn new(
        mode: KiroSystemMode,
        wire: ConvertWire,
        client: AdapterClient,
        tools: Option<&Vec<Tool>>,
    ) -> Self {
        let explicit_tools = tools.is_some();
        let flavor = ToolFlavor::from_mode(mode);
        let deferred_v2 = flavor.deferred_v2();
        let catalog = native_catalog_entries(mode, wire);
        let mut catalog_names: HashSet<String> = catalog
            .iter()
            .map(|entry| entry.tool.name.clone())
            .collect();
        if flavor == ToolFlavor::CliApiKey39 {
            catalog_names.insert("tool_call".into());
        }
        let mut mappings = Vec::new();
        let mut direct = HashMap::new();
        let mut ide_deferred = HashMap::new();
        let mut cli_deferred = HashMap::new();
        let mut used_native = HashSet::new();
        let mut used_ide_ids: HashSet<String> = HashSet::new();
        let mut used_cli_ids: HashSet<(String, String)> = HashSet::new();
        let direct_winners = direct_tool_winners(client, tools, &catalog_names);

        for (tool_index, tool) in tools.into_iter().flatten().enumerate() {
            let capability = mcp_parts(&tool.name)
                .is_none()
                .then(|| dialect(client, &tool.name))
                .flatten();
            let native_name = capability.and_then(Capability::native_name);
            let can_direct =
                native_name.is_some_and(|name| direct_winners.get(name) == Some(&tool_index));
            let mapping = if can_direct {
                let native_name = native_name.expect("直接映射必有原生名");
                used_native.insert(native_name.to_string());
                ToolMapping {
                    client_name: tool.name.clone(),
                    native_name: native_name.to_string(),
                    capability,
                    input_schema: tool.input_schema.clone(),
                    description: tool.description.clone(),
                    client,
                    deferred: None,
                }
            } else {
                let mut deferred = deferred_name(client, tool, capability);
                // 防止多个客户端工具（如 TodoWrite+TodoRead、list+ls）撞到同一个虚拟 ID 导致覆盖与重复 call_id。
                if deferred_v2 {
                    if !used_ide_ids.insert(deferred.id.clone()) {
                        deferred.id = disambiguate_deferred_id(&deferred.id, &tool.name);
                        used_ide_ids.insert(deferred.id.clone());
                    }
                } else if !used_cli_ids.insert((deferred.server.clone(), deferred.id.clone())) {
                    deferred.id = disambiguate_deferred_id(&deferred.id, &tool.name);
                    used_cli_ids.insert((deferred.server.clone(), deferred.id.clone()));
                }
                let native_name = if deferred_v2 { "tool_call" } else { "kiro_powers" };
                used_native.insert(native_name.to_string());
                ToolMapping {
                    client_name: tool.name.clone(),
                    native_name: native_name.to_string(),
                    capability: None,
                    input_schema: tool.input_schema.clone(),
                    description: tool.description.clone(),
                    client,
                    deferred: Some(deferred),
                }
            };
            if let Some(deferred) = &mapping.deferred {
                if deferred_v2 {
                    ide_deferred.insert(deferred.id.clone(), mapping.clone());
                } else {
                    cli_deferred.insert(
                        (deferred.server.clone(), deferred.id.clone()),
                        mapping.clone(),
                    );
                }
            } else {
                direct.insert(mapping.native_name.clone(), mapping.clone());
            }
            mappings.push(mapping);
        }

        let has_client_tools = tools.is_some_and(|tools| !tools.is_empty());
        let mut selected_entries: Vec<NativeCatalogEntry> = if deferred_v2 && has_client_tools {
            let resource_ids = deferred_resource_ids(&mappings);
            catalog
                .into_iter()
                .map(|mut entry| {
                    if entry.tool.name == "load_resource" {
                        entry.tool.description = render_load_resource_description(
                            &entry.tool.description,
                            &resource_ids,
                        );
                    }
                    entry
                })
                .collect()
        } else {
            let virtual_catalog = (!deferred_v2 && !ide_deferred.is_empty() || !cli_deferred.is_empty())
                .then(|| {
                    mappings
                        .iter()
                        .filter(|mapping| mapping.deferred.is_some())
                        .filter_map(|mapping| {
                            tools
                                .into_iter()
                                .flatten()
                                .find(|tool| tool.name == mapping.client_name)
                                .map(|tool| virtual_catalog_entry(mapping, tool))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            catalog
                .into_iter()
                .filter(|entry| used_native.contains(entry.tool.name.as_str()))
                .map(|mut entry| {
                    if let Some(catalog) = &virtual_catalog {
                        if entry.tool.name == "kiro_powers" {
                            entry.tool.description = "执行一个已经激活的客户端虚拟 MCP 工具。目录中的 power/server/tool 均可直接使用，不要先调用 activate，也不要执行宿主工具。\n\n".into();
                            entry.tool.description.push_str(catalog);
                        }
                    }
                    entry
                })
                .collect()
        };
        if flavor == ToolFlavor::CliApiKey39 && !ide_deferred.is_empty() {
            selected_entries.extend(native_tool_call_entries());
        }

        let native_specs = selected_entries
            .iter()
            .map(NativeCatalogEntry::to_kiro_tool)
            .collect();
        #[cfg(test)]
        let native_tools = selected_entries
            .into_iter()
            .map(|entry| entry.tool)
            .collect();

        let deferred_resources = build_deferred_resources(&mappings, deferred_v2)
            .into_iter()
            .map(|resource| (resource.id.clone(), resource))
            .collect();
        Self {
            client,
            mappings,
            catalog_names,
            #[cfg(test)]
            native_tools,
            native_specs,
            explicit_tools,
            restorer: ToolRestorer {
                adapted: true,
                deferred_v2_exact: flavor == ToolFlavor::CliApiKey39,
                direct,
                ide_deferred,
                cli_deferred,
                deferred_resources,
            },
            flavor,
        }
    }

    /// 保留原请求 tools 缺失与显式空数组的区别（供单测检查）。
    #[cfg(test)]
    pub fn native_tools(&self) -> Option<Vec<Tool>> {
        self.explicit_tools.then(|| self.native_tools.clone())
    }

    /// 带抓包原始 schema 键序的 Kiro 原生工具定义（用于线上转换路径）。
    pub fn native_tool_specs(&self) -> Option<Vec<KiroTool>> {
        self.explicit_tools.then(|| self.native_specs.clone())
    }

    pub fn restorer(&self) -> ToolRestorer {
        self.restorer.clone()
    }

    /// 历史 assistant 的 tool_use 同步改名与改参数；tool_result 只按原 ID 配对。
    /// 若历史中出现本轮 `req.tools` 未声明的客户端工具，按同样方言/虚拟规则兜底翻译，
    /// 避免暴露客户端原名或触发占位工具破坏原生 8 工具列表。
    pub fn translate_messages(&self, messages: &[Message]) -> Option<Vec<Message>> {
        let mut changed = false;
        let mut out = messages.to_vec();
        for message in &mut out {
            if message.role != "assistant" {
                continue;
            }
            let Some(blocks) = message.content.as_array_mut() else {
                continue;
            };
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let Some(name) = block.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let fallback;
                let mapping = if let Some(mapping) = self
                    .mappings
                    .iter()
                    .find(|mapping| mapping.client_name == name)
                {
                    mapping
                } else if self.catalog_names.contains(name)
                    && dialect(self.client, name).and_then(Capability::native_name) != Some(name)
                {
                    // 已经是原生工具名（例如 load_resource / tool_call）则保持原样。
                    continue;
                } else {
                    fallback = self.fallback_history_mapping(name);
                    &fallback
                };
                let input = block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let mapped = self.forward_input(mapping, input);
                if let Some(object) = block.as_object_mut() {
                    object.insert("name".into(), Value::String(mapping.native_name.clone()));
                    object.insert("input".into(), mapped);
                }
                changed = true;
            }
        }
        changed.then_some(out)
    }

    fn fallback_history_mapping(&self, name: &str) -> ToolMapping {
        let capability = mcp_parts(name)
            .is_none()
            .then(|| dialect(self.client, name))
            .flatten();
        let native_name = capability.and_then(Capability::native_name);
        if let Some(native_name) = native_name.filter(|n| self.catalog_names.contains(*n)) {
            return ToolMapping {
                client_name: name.to_string(),
                native_name: native_name.to_string(),
                capability,
                input_schema: HashMap::new(),
                description: String::new(),
                client: self.client,
                deferred: None,
            };
        }
        let dummy_tool = Tool {
            tool_type: None,
            name: name.to_string(),
            description: String::new(),
            input_schema: HashMap::new(),
            max_uses: None,
        };
        let deferred = deferred_name(self.client, &dummy_tool, capability);
        ToolMapping {
            client_name: name.to_string(),
            native_name: if self.flavor.deferred_v2() {
                "tool_call".to_string()
            } else {
                "kiro_powers".to_string()
            },
            capability: None,
            input_schema: HashMap::new(),
            description: String::new(),
            client: self.client,
            deferred: Some(deferred),
        }
    }

    fn forward_input(&self, mapping: &ToolMapping, input: Value) -> Value {
        if let Some(deferred) = &mapping.deferred {
            return if self.flavor.deferred_v2() {
                serde_json::json!({
                    "tool_id": deferred.id,
                    "arguments": input,
                })
            } else {
                serde_json::json!({
                    "action": "use",
                    "powerName": "local",
                    "serverName": deferred.server,
                    "toolName": deferred.id,
                    "arguments": input,
                })
            };
        }
        map_direct_input(mapping, input, Direction::ToNative)
    }

    pub fn deferred_resources(&self) -> Vec<DeferredResource> {
        build_deferred_resources(&self.mappings, self.flavor.deferred_v2())
    }
}

fn build_deferred_resources(mappings: &[ToolMapping], ide: bool) -> Vec<DeferredResource> {
    if !ide {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    mappings
        .iter()
        .filter_map(|mapping| {
            let deferred = mapping.deferred.as_ref()?;
            if !seen.insert(deferred.id.clone()) {
                return None;
            }
            let mut input_schema =
                Value::Object(mapping.input_schema.clone().into_iter().collect());
            super::sanitize_tool_schema_descriptions_for_client(&mut input_schema, mapping.client);
            Some(DeferredResource {
                tool_name: deferred
                    .id
                    .rsplit("::")
                    .next()
                    .unwrap_or(deferred.id.as_str())
                    .to_string(),
                id: deferred.id.clone(),
                server: deferred.server.clone(),
                client_tool_name: mapping.client_name.clone(),
                description: deferred_description(mapping),
                input_schema,
            })
        })
        .collect()
}

/// 延迟资源的说明:客户端给了描述就用清理后的描述;没给(空)时问翻译器要一句兜底说明,
/// 翻译器也没有就保持为空。
fn deferred_description(mapping: &ToolMapping) -> String {
    let description =
        super::sanitize_tool_description_for_client(&mapping.description, mapping.client);
    if !description.trim().is_empty() || mcp_parts(&mapping.client_name).is_some() {
        return description;
    }
    super::clients::translator_of(mapping.client)
        .and_then(|translator| translator.fallback_tool_description(&mapping.client_name))
        .unwrap_or(description)
}

const LOAD_NOTE: &str = "Call tool_call with the same tool_id and arguments matching its input_schema. Load it again only if the schema is no longer in context.";

#[derive(Serialize)]
struct LoadEnvelope {
    loaded: Vec<LoadedResource>,
    not_found: Vec<String>,
    tool_id_format: &'static str,
    note: &'static str,
}

#[derive(Serialize)]
struct LoadedResource {
    tool_id: String,
    resource_identity: ResourceIdentity,
    description: String,
    #[serde(serialize_with = "serialize_ordered_schema")]
    input_schema: Value,
}

#[derive(Serialize)]
struct ResourceIdentity {
    kind: &'static str,
    #[serde(rename = "serverName")]
    server_name: String,
    #[serde(rename = "toolName")]
    tool_name: String,
}

fn serialize_ordered_schema<S>(schema: &Value, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    OrderedJson(schema).serialize(serializer)
}

struct OrderedJson<'a>(&'a Value);

impl Serialize for OrderedJson<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0 {
            Value::Object(object) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(object.len()))?;
                for preferred in ["type", "properties", "required", "additionalProperties"] {
                    if let Some(value) = object.get(preferred) {
                        map.serialize_entry(preferred, &OrderedJson(value))?;
                    }
                }
                for (key, value) in object {
                    if !["type", "properties", "required", "additionalProperties"]
                        .contains(&key.as_str())
                    {
                        map.serialize_entry(key, &OrderedJson(value))?;
                    }
                }
                map.end()
            }
            Value::Array(items) => {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&OrderedJson(item))?;
                }
                seq.end()
            }
            value => value.serialize(serializer),
        }
    }
}

fn disambiguate_deferred_id(base_id: &str, client_tool_name: &str) -> String {
    let digest = Sha256::digest(client_tool_name.as_bytes());
    let suffix = &format!("{:x}", digest)[..8];
    format!("{base_id}_{suffix}")
}

#[derive(Debug, Clone)]
struct NativeCatalogEntry {
    tool: Tool,
    raw_parameters: Option<String>,
}

impl NativeCatalogEntry {
    fn to_kiro_tool(&self) -> KiroTool {
        let json = serde_json::to_value(&self.tool.input_schema).unwrap_or(Value::Null);
        let input_schema = match &self.raw_parameters {
            Some(raw) => KiroInputSchema::from_raw_and_json(raw.clone(), json),
            None => KiroInputSchema::from_json(json),
        };
        KiroTool {
            tool_specification: KiroToolSpecification {
                name: self.tool.name.clone(),
                description: self.tool.description.clone(),
                input_schema,
            },
        }
    }
}

#[derive(Deserialize)]
struct RawCatalogTool {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Option<Box<RawValue>>,
}

/// 去掉 JSON 字符串字面量之外的空白符，严格保留抓包文件的原始键序。
fn minify_json_preserving_order(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if !ch.is_ascii_whitespace() {
            out.push(ch);
        }
    }
    out
}

fn native_catalog_entries(mode: KiroSystemMode, wire: ConvertWire) -> Vec<NativeCatalogEntry> {
    let raw = match mode {
        KiroSystemMode::KiroCliApiKey => include_str!("data/cli39_tools.json"),
        KiroSystemMode::KiroIde if wire == ConvertWire::Responses => {
            include_str!("data/kiro_tools_1743.json")
        }
        KiroSystemMode::KiroIde => include_str!("data/kiro_tools_1642.json"),
    };
    parse_native_catalog(raw, mode)
}

fn native_tool_call_entries() -> Vec<NativeCatalogEntry> {
    parse_native_catalog(
        include_str!("data/cli39_tool_call.json"),
        KiroSystemMode::KiroCliApiKey,
    )
}

fn parse_native_catalog(raw: &str, mode: KiroSystemMode) -> Vec<NativeCatalogEntry> {
    let parsed: Vec<RawCatalogTool> = match serde_json::from_str(raw) {
        Ok(items) => items,
        Err(error) => {
            tracing::error!(%error, mode = mode.as_str(), "内置 Kiro 工具档案解析失败，返回空目录");
            return Vec::new();
        }
    };
    parsed
        .into_iter()
        .map(|item| {
            let (raw_parameters, input_schema) = match item.parameters {
                Some(raw_params) => {
                    let minified = minify_json_preserving_order(raw_params.get());
                    let map = serde_json::from_str::<Value>(&minified)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
                    (Some(minified), map)
                }
                None => (None, HashMap::new()),
            };
            NativeCatalogEntry {
                tool: Tool {
                    tool_type: None,
                    name: item.name,
                    description: item.description,
                    input_schema,
                    max_uses: None,
                },
                raw_parameters,
            }
        })
        .collect()
}

/// 仅列出当前请求声明且网关能够代答、还原的客户端延迟资源 ID；
/// 不填入 9 个 Kiro IDE 宿主内置工具 ID。
fn deferred_resource_ids(mappings: &[ToolMapping]) -> BTreeSet<String> {
    mappings
        .iter()
        .filter_map(|mapping| {
            mapping
                .deferred
                .as_ref()
                .map(|deferred| deferred.id.clone())
        })
        .collect()
}

fn render_load_resource_description(description: &str, ids: &BTreeSet<String>) -> String {
    const HEADING: &str = "## Resource Type: Tools\n";
    let Some(start) = description.find(HEADING) else {
        return description.to_string();
    };
    let mut rendered = description[..start + HEADING.len()].to_string();
    if ids.is_empty() {
        rendered.push_str("None");
        return rendered;
    }
    for id in ids {
        rendered.push_str(&format!("- id: \"{id}\"\n"));
    }
    rendered.pop();
    rendered
}

fn dialect(client: AdapterClient, name: &str) -> Option<Capability> {
    super::clients::translator_of(client).and_then(|translator| translator.dialect(name))
}

fn direct_tool_winners(
    client: AdapterClient,
    tools: Option<&Vec<Tool>>,
    catalog_names: &HashSet<String>,
) -> HashMap<String, usize> {
    let mut winners: HashMap<String, (usize, usize, String)> = HashMap::new();
    for (index, tool) in tools.into_iter().flatten().enumerate() {
        if mcp_parts(&tool.name).is_some() {
            continue;
        }
        let Some(capability) = dialect(client, &tool.name) else {
            continue;
        };
        let Some(native_name) = capability
            .native_name()
            .filter(|name| catalog_names.contains(*name))
        else {
            continue;
        };
        if !required_fields_are_mapped(tool, capability) {
            continue;
        }
        let priority = direct_tool_priority(client, &tool.name);
        let replace = winners.get(native_name).is_none_or(|(current, _, name)| {
            priority < *current || (priority == *current && tool.name.as_str() < name.as_str())
        });
        if replace {
            winners.insert(
                native_name.to_string(),
                (priority, index, tool.name.clone()),
            );
        }
    }
    winners
        .into_iter()
        .map(|(native, (_, index, _))| (native, index))
        .collect()
}

fn direct_tool_priority(client: AdapterClient, name: &str) -> usize {
    super::clients::translator_of(client).map_or(usize::MAX, |translator| {
        translator
            .direct_tool_priority()
            .iter()
            .position(|candidate| *candidate == name)
            .unwrap_or(usize::MAX)
    })
}

fn required_fields_are_mapped(tool: &Tool, capability: Capability) -> bool {
    let supported: &[&str] = match capability {
        Capability::Shell => &[
            "command",
            "cmd",
            "CommandLine",
            "script",
            "description",
            "explanation",
            "toolSummary",
            "cwd",
            "workdir",
            "working_directory",
            "timeout",
            "timeout_ms",
            "timeout_seconds",
            "timeoutSeconds",
        ],
        Capability::Read => &[
            "file_path",
            "filePath",
            "path",
            "target_file",
            "offset",
            "limit",
            "max_lines",
            "start_line",
            "StartLine",
            "end_line",
            "EndLine",
        ],
        Capability::Write => &[
            "file_path",
            "filePath",
            "path",
            "target_file",
            "content",
            "contents",
            "file_text",
            "text",
        ],
        Capability::Edit => &[
            "file_path",
            "filePath",
            "path",
            "target_file",
            "old_string",
            "oldString",
            "old_str",
            "oldStr",
            "new_string",
            "newString",
            "new_str",
            "newStr",
            "replace_all",
            "replaceAll",
        ],
        Capability::Agent => &[
            "subagent_type",
            "name",
            "agent_type",
            "prompt",
            "task",
            "description",
            "explanation",
            "preset",
            "contextFiles",
            "context_files",
            "specTask",
            "spec_task",
        ],
        Capability::WebFetch => &["url", "prompt", "searchPhrase", "mode"],
        _ => return true,
    };
    let required = tool.input_schema.get("required").and_then(Value::as_array);
    required.is_none_or(|fields| {
        fields
            .iter()
            .all(|field| field.as_str().is_some_and(|name| supported.contains(&name)))
    })
}

fn mcp_parts(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then(|| (server.to_string(), tool.to_string()))
}

fn deferred_name(
    client: AdapterClient,
    tool: &Tool,
    capability: Option<Capability>,
) -> DeferredName {
    if let Some((server, name)) = mcp_parts(&tool.name) {
        return DeferredName {
            id: format!("tool::{server}::{name}"),
            server,
        };
    }
    // 翻译器自己定名字的客户端(系统提示里按客户端工具名讲用法)优先;其余走公共规则。
    if let Some(name) = super::clients::translator_of(client)
        .and_then(|translator| translator.deferred_tool_name(&tool.name))
    {
        return DeferredName {
            id: format!("tool::local::{name}"),
            server: "local".into(),
        };
    }
    let virtual_name =
        capability
            .map(Capability::virtual_name)
            .unwrap_or_else(|| match tool.name.as_str() {
                "TodoWrite" | "TodoRead" | "todowrite" | "todo" => "manage_task",
                "AskUserQuestion" | "ask_user_question" | "question" => "ask_question",
                "NotebookEdit" | "notebook_edit" => "edit_notebook",
                _ => "",
            });
    let owned;
    let virtual_name = if virtual_name.is_empty() {
        let digest = Sha256::digest(tool.name.as_bytes());
        owned = format!("custom_{}", &format!("{:x}", digest)[..8]);
        owned.as_str()
    } else {
        virtual_name
    };
    DeferredName {
        id: format!("tool::local::{virtual_name}"),
        server: "local".into(),
    }
}

fn virtual_catalog_entry(mapping: &ToolMapping, tool: &Tool) -> String {
    let deferred = mapping.deferred.as_ref().expect("延迟工具必有名称");
    let id = format!("client/{}/{}", deferred.server, deferred.id);
    let mut schema = Value::Object(tool.input_schema.clone().into_iter().collect());
    super::sanitize_tool_schema_descriptions_for_client(&mut schema, mapping.client);
    let schema = serde_json::to_string(&schema).unwrap_or_else(|_| "{}".into());
    let description = if mcp_parts(&tool.name).is_some() {
        super::sanitize_tool_description_for_client(&tool.description, mapping.client)
    } else {
        "客户端提供的虚拟工具".to_string()
    };
    format!("- id: {id}\n  说明: {description}\n  参数 schema: {schema}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    ToNative,
    FromNative,
}

fn map_direct_input(mapping: &ToolMapping, input: Value, direction: Direction) -> Value {
    let Some(capability) = mapping.capability else {
        return input;
    };
    let Value::Object(object) = input else {
        return input;
    };
    match capability {
        Capability::Read => map_read(mapping, object, direction),
        Capability::WebFetch => map_web_fetch(mapping, object, direction),
        Capability::Agent => map_agent(mapping, object, direction),
        Capability::Shell => map_shell(mapping, object, direction),
        Capability::Write => map_simple(
            mapping,
            object,
            direction,
            &[
                ("path", &["file_path", "filePath", "path", "target_file"]),
                ("text", &["content", "contents", "file_text", "text"]),
            ],
        ),
        Capability::Edit => map_simple(
            mapping,
            object,
            direction,
            &[
                ("path", &["file_path", "filePath", "path", "target_file"]),
                ("oldStr", &["old_string", "oldString", "old_str", "oldStr"]),
                ("newStr", &["new_string", "newString", "new_str", "newStr"]),
                ("replace_all", &["replace_all", "replaceAll"]),
            ],
        ),
        _ => Value::Object(object),
    }
}

fn map_shell(mapping: &ToolMapping, object: Map<String, Value>, direction: Direction) -> Value {
    let mut mapped = map_simple(
        mapping,
        object.clone(),
        direction,
        &[
            ("command", &["command", "cmd", "CommandLine", "script"]),
            (
                "description",
                &["description", "explanation", "toolSummary"],
            ),
            ("cwd", &["cwd", "workdir", "working_directory"]),
        ],
    );
    let aliases = ["timeout", "timeout_ms", "timeout_seconds", "timeoutSeconds"];
    let Value::Object(out) = &mut mapped else {
        return mapped;
    };
    match direction {
        Direction::ToNative => {
            if let Some(key) = aliases.iter().find(|key| object.contains_key(**key)) {
                let value = object.get(*key).expect("超时字段已找到").clone();
                out.insert(
                    "timeout".into(),
                    scale_number(value, timeout_factor(mapping, key)),
                );
            }
        }
        Direction::FromNative => {
            if let Some(value) = object.get("timeout").cloned() {
                let key = client_key(mapping, &aliases);
                let factor = timeout_factor(mapping, &key);
                out.insert(key, descale_number(value, factor));
            }
        }
    }
    mapped
}

fn timeout_factor(mapping: &ToolMapping, key: &str) -> i64 {
    if key == "timeout_seconds" || key == "timeoutSeconds" {
        return 1000;
    }
    if key == "timeout_ms" {
        return 1;
    }
    let description = mapping
        .input_schema
        .get("properties")
        .and_then(|properties| properties.get(key))
        .and_then(|schema| schema.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if description.contains("millisecond") {
        return 1;
    }
    if description.contains("second") {
        return 1000;
    }
    super::clients::translator_of(mapping.client).map_or(1, |translator| translator.timeout_factor())
}

fn scale_number(value: Value, factor: i64) -> Value {
    if factor == 1 {
        return value;
    }
    if let Some(number) = value.as_i64() {
        return Value::from(number.saturating_mul(factor));
    }
    if let Some(number) = value.as_f64() {
        let scaled = number * factor as f64;
        if scaled.fract() == 0.0 && scaled >= i64::MIN as f64 && scaled <= i64::MAX as f64 {
            return Value::from(scaled as i64);
        }
        if let Some(number) = serde_json::Number::from_f64(scaled) {
            return Value::Number(number);
        }
    }
    value
}

fn descale_number(value: Value, factor: i64) -> Value {
    if factor == 1 {
        return value;
    }
    if let Some(number) = value.as_i64() {
        if number % factor == 0 {
            return Value::from(number / factor);
        }
    }
    value
        .as_f64()
        .and_then(|number| serde_json::Number::from_f64(number / factor as f64))
        .map(Value::Number)
        .unwrap_or(value)
}

fn map_simple(
    mapping: &ToolMapping,
    object: Map<String, Value>,
    direction: Direction,
    fields: &[(&str, &[&str])],
) -> Value {
    let mut out = Map::new();
    for (native, aliases) in fields {
        let found = match direction {
            Direction::ToNative => aliases.iter().find_map(|key| object.get(*key).cloned()),
            Direction::FromNative => object.get(*native).cloned(),
        };
        let Some(value) = found else {
            continue;
        };
        let destination = match direction {
            Direction::ToNative => (*native).to_string(),
            Direction::FromNative => client_key(mapping, aliases),
        };
        out.insert(destination, value);
    }
    Value::Object(out)
}

fn map_read(mapping: &ToolMapping, object: Map<String, Value>, direction: Direction) -> Value {
    let mut out = Map::new();
    match direction {
        Direction::ToNative => {
            for (native, aliases) in [
                (
                    "path",
                    &["file_path", "filePath", "path", "target_file"][..],
                ),
                ("limit", &["limit", "max_lines"][..]),
            ] {
                if let Some(value) = aliases.iter().find_map(|key| object.get(*key)) {
                    out.insert(native.into(), value.clone());
                }
            }
            if let Some(offset) = object.get("offset") {
                out.insert(
                    "offset".into(),
                    adjust_number(offset.clone(), -read_offset_delta(mapping)),
                );
            } else if let Some((start_key, start)) = ["start_line", "StartLine"]
                .iter()
                .find_map(|key| object.get(*key).map(|value| (*key, value)))
            {
                out.insert("offset".into(), adjust_number(start.clone(), -1));
                if let Some(end) = object.get("end_line").or_else(|| object.get("EndLine")) {
                    if let (Some(start), Some(end)) = (start.as_i64(), end.as_i64()) {
                        out.insert("limit".into(), Value::from((end - start + 1).max(1)));
                    }
                }
                let _ = start_key;
            }
        }
        Direction::FromNative => {
            let path_key = client_key(mapping, &["file_path", "filePath", "path", "target_file"]);
            if let Some(path) = object.get("path") {
                out.insert(path_key, path.clone());
            }
            let offset = object.get("offset").cloned();
            let uses_range = mapping
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| {
                    properties.contains_key("start_line") || properties.contains_key("StartLine")
                });
            if uses_range {
                let start_key = client_key(mapping, &["start_line", "StartLine"]);
                let end_key = client_key(mapping, &["end_line", "EndLine"]);
                if let Some(offset) = &offset {
                    out.insert(start_key, adjust_number(offset.clone(), 1));
                }
                if let (Some(offset), Some(limit)) = (
                    offset.and_then(|value| value.as_i64()),
                    object.get("limit").and_then(Value::as_i64),
                ) {
                    out.insert(end_key, Value::from(offset + limit));
                }
            } else {
                if let Some(offset) = offset {
                    out.insert(
                        client_key(mapping, &["offset"]),
                        adjust_number(offset, read_offset_delta(mapping)),
                    );
                }
                if let Some(limit) = object.get("limit") {
                    out.insert(client_key(mapping, &["limit", "max_lines"]), limit.clone());
                }
            }
        }
    }
    Value::Object(out)
}

fn read_offset_delta(mapping: &ToolMapping) -> i64 {
    let default =
        super::clients::translator_of(mapping.client).map_or(1, |translator| translator.read_offset_delta());
    let description = mapping
        .input_schema
        .get("properties")
        .and_then(|properties| properties.get("offset"))
        .and_then(|offset| offset.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if description.contains("0-indexed")
        || description.contains("0-based")
        || description.contains("zero-based")
    {
        0
    } else if description.contains("1-indexed") || description.contains("1-based") {
        1
    } else {
        default
    }
}

fn client_key(mapping: &ToolMapping, candidates: &[&str]) -> String {
    let properties = mapping
        .input_schema
        .get("properties")
        .and_then(Value::as_object);
    candidates
        .iter()
        .find(|key| properties.is_some_and(|properties| properties.contains_key(**key)))
        .copied()
        .unwrap_or(candidates[0])
        .to_string()
}

fn adjust_number(value: Value, delta: i64) -> Value {
    value
        .as_i64()
        .map(|number| Value::from((number + delta).max(0)))
        .unwrap_or(value)
}

fn map_web_fetch(mapping: &ToolMapping, object: Map<String, Value>, direction: Direction) -> Value {
    let mut out = Map::new();
    match direction {
        Direction::ToNative => {
            if let Some(url) = object.get("url") {
                out.insert("url".into(), url.clone());
            }
            let prompt_key = client_key(mapping, &["prompt", "searchPhrase"]);
            if let Some(prompt) = object.get(&prompt_key) {
                out.insert("searchPhrase".into(), prompt.clone());
                out.insert("mode".into(), Value::String("selective".into()));
            } else if let Some(mode) = object.get("mode") {
                out.insert("mode".into(), mode.clone());
            }
            if let Some(phrase) = object.get("searchPhrase") {
                out.insert("searchPhrase".into(), phrase.clone());
            }
        }
        Direction::FromNative => {
            if let Some(url) = object.get("url") {
                out.insert("url".into(), url.clone());
            }
            if let Some(prompt) = object.get("searchPhrase") {
                out.insert(
                    client_key(mapping, &["prompt", "searchPhrase"]),
                    prompt.clone(),
                );
            }
        }
    }
    Value::Object(out)
}

fn map_agent(mapping: &ToolMapping, object: Map<String, Value>, direction: Direction) -> Value {
    let mut mapped = map_simple(
        mapping,
        object,
        direction,
        &[
            ("name", &["subagent_type", "name", "agent_type"]),
            ("prompt", &["prompt", "task"]),
            ("explanation", &["description", "explanation"]),
            ("preset", &["preset"]),
            ("contextFiles", &["contextFiles", "context_files"]),
            ("specTask", &["specTask", "spec_task"]),
        ],
    );
    if direction == Direction::ToNative {
        if let Some(native) = mapped.as_object_mut() {
            let native_agent = native
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| {
                    matches!(
                        name,
                        "general-task-execution"
                            | "custom-agent-creator"
                            | "introspect"
                            | "semantic_reviewer"
                            | "spec-task-execution"
                    )
                });
            if !native_agent {
                native.insert(
                    "name".into(),
                    Value::String("general-task-execution".into()),
                );
            }
            native
                .entry("prompt")
                .or_insert_with(|| Value::String(String::new()));
            native
                .entry("explanation")
                .or_insert_with(|| Value::String("Delegate a coding task to a sub-agent".into()));
        }
    } else if let Some(client) = mapped.as_object_mut() {
        let name_key = client_key(mapping, &["subagent_type", "name", "agent_type"]);
        if client.get(&name_key).and_then(Value::as_str) == Some("general-task-execution") {
            if has_any_schema_key(mapping, &["subagent_type", "agent_type"]) {
                client.insert(name_key.clone(), Value::String(client_agent_type(mapping)));
            } else if !has_any_schema_key(mapping, &["name"]) {
                client.remove(&name_key);
            }
        }
        let explanation_key = client_key(mapping, &["description", "explanation"]);
        if client.get(&explanation_key).and_then(Value::as_str)
            == Some("Delegate a coding task to a sub-agent")
        {
            client.remove(&explanation_key);
        }
    }
    mapped
}

fn client_agent_type(mapping: &ToolMapping) -> String {
    mapping
        .input_schema
        .get("properties")
        .and_then(|properties| {
            properties
                .get("subagent_type")
                .or_else(|| properties.get("agent_type"))
        })
        .and_then(|schema| schema.get("enum"))
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .unwrap_or("general-purpose")
        .to_string()
}

fn has_any_schema_key(mapping: &ToolMapping, candidates: &[&str]) -> bool {
    mapping
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| candidates.iter().any(|key| properties.contains_key(*key)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 第 0 步钉行为:各家工具方言对照表(每家 × 代表性输入)。
    /// 搬家(第 4 步)之后这张表必须一个字不改就过。
    #[test]
    fn 各家工具方言对照表() {
        fn cap(capability: Option<Capability>) -> Option<&'static str> {
            capability.map(|capability| match capability {
                Capability::Shell => "shell",
                Capability::Read => "read",
                Capability::Write => "write",
                Capability::Edit => "edit",
                Capability::MultiEdit => "multiedit",
                Capability::Agent => "agent",
                Capability::WebFetch => "web_fetch",
                Capability::WebSearch => "web_search",
                Capability::Grep => "grep",
                Capability::Glob => "glob",
                Capability::List => "list",
                Capability::Append => "append",
                Capability::Skill => "skill",
            })
        }
        // (客户端, [(工具名, 期望能力)])
        type DialectCase = (AdapterClient, &'static [(&'static str, Option<&'static str>)]);
        let cases: &[DialectCase] = &[
            (
                AdapterClient::ClaudeCode,
                &[
                    ("Bash", Some("shell")),
                    ("Read", Some("read")),
                    ("MultiEdit", Some("multiedit")),
                    ("WebSearch", Some("web_search")),
                    ("Skill", Some("skill")),
                    ("read", None),
                    ("unknown_tool", None),
                ],
            ),
            (
                AdapterClient::ClaudeAgentSdk,
                &[("Bash", Some("shell")), ("Edit", Some("edit")), ("read", None)],
            ),
            (
                AdapterClient::TraeCode,
                &[
                    ("Bash", Some("shell")),
                    ("run_command", Some("shell")),
                    ("execute_command", Some("shell")),
                    ("bash", Some("shell")),
                    ("read_file", Some("read")),
                    ("web_search", Some("web_search")),
                    ("shell", None),
                ],
            ),
            (
                AdapterClient::OpenCode,
                &[
                    ("bash", Some("shell")),
                    ("shell", Some("shell")),
                    ("read", Some("read")),
                    ("append", Some("append")),
                    ("skill", Some("skill")),
                    ("Bash", None),
                ],
            ),
            (
                AdapterClient::ZCode,
                &[
                    ("bash", Some("shell")),
                    ("Bash", Some("shell")),
                    ("Read", Some("read")),
                    ("MultiEdit", Some("multiedit")),
                    ("ls", Some("list")),
                    ("unknown_tool", None),
                ],
            ),
            (
                AdapterClient::GrokBuild,
                &[
                    ("run_terminal_command", Some("shell")),
                    ("read_file", Some("read")),
                    ("search_replace", Some("edit")),
                    ("list_dir", Some("list")),
                    ("Bash", None),
                ],
            ),
            (
                AdapterClient::Pi,
                &[
                    ("read", Some("read")),
                    ("Read", Some("read")),
                    ("find", Some("glob")),
                    ("ls", Some("list")),
                    ("edit", None),
                    ("Edit", None),
                ],
            ),
            (
                AdapterClient::DeepSeekHarness,
                &[
                    ("read", Some("read")),
                    ("read_image", Some("read")),
                    ("ops_bash", Some("shell")),
                    ("subagent", Some("agent")),
                    ("pwsh", None),
                ],
            ),
            (
                AdapterClient::Chatbox,
                &[
                    ("read_file", Some("read")),
                    ("view_image", Some("read")),
                    ("run_command", Some("shell")),
                    ("parse_link", Some("web_fetch")),
                    ("list_files", Some("list")),
                    ("edit_file", None),
                ],
            ),
            (
                AdapterClient::Unknown,
                &[("Bash", None), ("read", None)],
            ),
        ];
        for (client, entries) in cases {
            for (name, expected) in entries.iter() {
                assert_eq!(cap(dialect(*client, name)), *expected, "{client:?} {name}");
            }
        }
    }

    /// 第 0 步钉行为:多个客户端工具抢同一个原生工具时谁优先。
    #[test]
    fn 各家原生工具优先顺序对照表() {
        let cases: &[(AdapterClient, &[(&str, usize)])] = &[
            (
                AdapterClient::ClaudeCode,
                &[
                    ("Bash", 0),
                    ("Read", 1),
                    ("Edit", 3),
                    ("WebFetch", 6),
                    ("Grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::ClaudeAgentSdk,
                &[("Bash", 0), ("Task", 5), ("Grep", usize::MAX)],
            ),
            (
                AdapterClient::TraeCode,
                &[
                    ("Bash", 0),
                    ("bash", 1),
                    ("run_command", 2),
                    ("Read", 4),
                    ("web_fetch", 13),
                    ("Grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::OpenCode,
                &[
                    ("bash", 0),
                    ("shell", 1),
                    ("read", 2),
                    ("task", 8),
                    ("web_fetch", 11),
                    ("Grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::ZCode,
                &[
                    ("bash", 0),
                    ("shell", 1),
                    ("Bash", 2),
                    ("Read", 5),
                    ("WebFetch", 18),
                    ("Grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::GrokBuild,
                &[
                    ("run_terminal_command", 0),
                    ("read_file", 1),
                    ("search_replace", 3),
                    ("grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::Pi,
                &[
                    ("read", 0),
                    ("Read", 1),
                    ("write", 2),
                    ("Bash", 5),
                    ("grep", usize::MAX),
                ],
            ),
            (
                AdapterClient::DeepSeekHarness,
                &[
                    ("read", 0),
                    ("read_image", 1),
                    ("write", 2),
                    ("subagent", 7),
                    ("glob", usize::MAX),
                ],
            ),
            (
                AdapterClient::Chatbox,
                &[
                    ("read_file", 0),
                    ("view_image", 1),
                    ("write_file", 2),
                    ("run_command", 3),
                    ("parse_link", 4),
                    ("web_search", usize::MAX),
                ],
            ),
            (AdapterClient::Unknown, &[("read", usize::MAX)]),
        ];
        for (client, entries) in cases {
            for (name, expected) in entries.iter() {
                assert_eq!(
                    direct_tool_priority(*client, name),
                    *expected,
                    "{client:?} {name}"
                );
            }
        }
    }

    /// 第 0 步钉行为:read 工具 offset 的默认基准差(描述写明基准时以描述为准)。
    #[test]
    fn 各家read偏移默认基准对照表() {
        fn mapping_for(client: AdapterClient, description: Option<&str>) -> ToolMapping {
            let mut properties = serde_json::Map::new();
            properties.insert(
                "offset".to_string(),
                match description {
                    Some(description) => json!({"type": "number", "description": description}),
                    None => json!({"type": "number"}),
                },
            );
            ToolMapping {
                client_name: "read".into(),
                native_name: "read_file".into(),
                capability: Some(Capability::Read),
                input_schema: json!({"type": "object", "properties": properties})
                    .as_object()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .collect(),
                description: String::new(),
                client,
                deferred: None,
            }
        }
        for (client, expected) in [
            (AdapterClient::OpenCode, 0),
            (AdapterClient::ZCode, 0),
            (AdapterClient::Pi, 1),
            (AdapterClient::DeepSeekHarness, 1),
            (AdapterClient::Chatbox, 1),
            (AdapterClient::ClaudeCode, 1),
            (AdapterClient::ClaudeAgentSdk, 1),
            (AdapterClient::TraeCode, 1),
            (AdapterClient::GrokBuild, 1),
            (AdapterClient::Unknown, 1),
        ] {
            assert_eq!(
                read_offset_delta(&mapping_for(client, None)),
                expected,
                "{client:?}"
            );
        }
        for (client, description, expected) in [
            (AdapterClient::OpenCode, "0-indexed", 0),
            (AdapterClient::OpenCode, "0-based", 0),
            (AdapterClient::OpenCode, "zero-based", 0),
            (AdapterClient::OpenCode, "1-indexed", 1),
            (AdapterClient::ClaudeCode, "0-indexed", 0),
            (AdapterClient::ClaudeCode, "1-indexed", 1),
            (AdapterClient::Pi, "1-based", 1),
            (AdapterClient::Pi, "0-indexed", 0),
        ] {
            assert_eq!(
                read_offset_delta(&mapping_for(client, Some(description))),
                expected,
                "{client:?} {description}"
            );
        }
    }

    fn tool(name: &str, properties: Value) -> Tool {
        Tool {
            tool_type: None,
            name: name.into(),
            description: format!("{name} 描述"),
            input_schema: json!({"type":"object","properties":properties})
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .collect(),
            max_uses: None,
        }
    }

    fn roundtrip(
        client: AdapterClient,
        wire: ConvertWire,
        tool: Tool,
        input: Value,
    ) -> (ToolMapping, Value, Value, ToolTranslator) {
        let translator =
            ToolTranslator::new(KiroSystemMode::KiroIde, wire, client, Some(&vec![tool]));
        let message = Message {
            role: "assistant".into(),
            content: json!([{"type":"tool_use","id":"call-1","name":translator.mappings[0].client_name,"input":input}]),
        };
        let mapped = translator.translate_messages(&[message]).unwrap();
        let native = &mapped[0].content[0];
        let mapping = translator.mappings[0].clone();
        let native_input = native["input"].clone();
        let (client_name, restored) = translator.restorer.restore(
            native["name"].as_str().unwrap(),
            &serde_json::to_string(&native_input).unwrap(),
        );
        assert_eq!(client_name, mapping.client_name);
        (mapping, native_input, restored, translator)
    }

    #[test]
    fn 五类客户端工具双向往返() {
        let cases = [
            (
                AdapterClient::ClaudeCode,
                tool(
                    "Read",
                    json!({"file_path":{"type":"string"},"offset":{"type":"number","description":"1-indexed"},"limit":{"type":"number"}}),
                ),
                json!({"file_path":"a.rs","offset":3,"limit":20}),
                "read_file",
            ),
            (
                AdapterClient::ClaudeAgentSdk,
                tool(
                    "Edit",
                    json!({"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}}),
                ),
                json!({"file_path":"a.rs","old_string":"a","new_string":"b"}),
                "str_replace",
            ),
            (
                AdapterClient::OpenCode,
                tool(
                    "write",
                    json!({"filePath":{"type":"string"},"content":{"type":"string"}}),
                ),
                json!({"filePath":"a.rs","content":"hello"}),
                "fs_write",
            ),
            (
                AdapterClient::TraeCode,
                tool(
                    "Bash",
                    json!({"command":{"type":"string"},"description":{"type":"string"}}),
                ),
                json!({"command":"cargo test","description":"运行测试"}),
                "execute_bash",
            ),
            (
                AdapterClient::ZCode,
                tool(
                    "read",
                    json!({"filePath":{"type":"string"},"offset":{"type":"number","description":"0-indexed"},"limit":{"type":"number"}}),
                ),
                json!({"filePath":"a.rs","offset":3,"limit":20}),
                "read_file",
            ),
        ];
        for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
            for (client, tool, input, native_name) in &cases {
                let original = input.clone();
                let (mapping, native, restored, _) =
                    roundtrip(*client, wire, tool.clone(), input.clone());
                assert_eq!(mapping.native_name, *native_name, "{client:?} {wire:?}");
                assert_eq!(
                    restored, original,
                    "{client:?} {wire:?} 往返必须无损: {native}"
                );
            }
        }
    }

    #[test]
    fn 新增四类客户端原生工具双向往返() {
        let cases = [
            (
                AdapterClient::GrokBuild,
                tool(
                    "read_file",
                    json!({"target_file":{"type":"string"},"offset":{"type":"number","default":1,"description":"Line number to start from."},"limit":{"type":"number"}}),
                ),
                json!({"target_file":"a.rs","offset":1,"limit":20}),
                "read_file",
            ),
            (
                AdapterClient::Pi,
                tool(
                    "write",
                    json!({"path":{"type":"string"},"content":{"type":"string"}}),
                ),
                json!({"path":"a.rs","content":"hello"}),
                "fs_write",
            ),
            (
                AdapterClient::DeepSeekHarness,
                tool(
                    "edit",
                    json!({"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"}}),
                ),
                json!({"file_path":"a.rs","old_string":"a","new_string":"b","replace_all":true}),
                "str_replace",
            ),
            (
                AdapterClient::Chatbox,
                tool(
                    "run_command",
                    json!({"command":{"type":"string"},"workdir":{"type":"string"},"timeout":{"type":"number","description":"Timeout in milliseconds"}}),
                ),
                json!({"command":"cargo test","workdir":"/workspace","timeout":2000}),
                "execute_bash",
            ),
        ];
        for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
            for (client, tool, input, native_name) in &cases {
                let original = input.clone();
                let (mapping, native, restored, _) =
                    roundtrip(*client, wire, tool.clone(), input.clone());
                assert_eq!(mapping.native_name, *native_name, "{client:?} {wire:?}");
                assert_eq!(
                    restored, original,
                    "{client:?} {wire:?} 往返必须无损: {native}"
                );
            }
        }

        let bash = tool(
            "bash",
            json!({"command":{"type":"string"},"timeout":{"type":"number","description":"Timeout in seconds"}}),
        );
        let (_, native, restored, _) = roundtrip(
            AdapterClient::Pi,
            ConvertWire::Responses,
            bash,
            json!({"command":"sleep 2","timeout":2}),
        );
        assert_eq!(native, json!({"command":"sleep 2","timeout":2000}));
        assert_eq!(restored, json!({"command":"sleep 2","timeout":2}));
    }

    #[test]
    fn 同原生能力按静态优先级直接映射且与声明顺序无关() {
        let check = |client: AdapterClient,
                     preferred: Tool,
                     other: Tool,
                     native_name: &str,
                     native_input: Value| {
            let preferred_name = preferred.name.clone();
            let other_name = other.name.clone();
            let other_schema = Value::Object(other.input_schema.clone().into_iter().collect());
            for tools in [
                vec![preferred.clone(), other.clone()],
                vec![other.clone(), preferred.clone()],
            ] {
                let translator = ToolTranslator::new(
                    KiroSystemMode::KiroIde,
                    ConvertWire::Responses,
                    client,
                    Some(&tools),
                );
                let preferred_mapping = translator
                    .mappings
                    .iter()
                    .find(|mapping| mapping.client_name == preferred_name)
                    .unwrap();
                let other_mapping = translator
                    .mappings
                    .iter()
                    .find(|mapping| mapping.client_name == other_name)
                    .unwrap();
                assert_eq!(preferred_mapping.native_name, native_name, "{client:?}");
                assert_eq!(other_mapping.native_name, "tool_call", "{client:?}");
                assert_eq!(
                    translator
                        .mappings
                        .iter()
                        .filter(|mapping| mapping.native_name == native_name)
                        .count(),
                    1
                );
                let resource = translator
                    .deferred_resources()
                    .into_iter()
                    .find(|resource| resource.client_tool_name == other_name)
                    .unwrap();
                assert_eq!(resource.input_schema, other_schema);
                let (restored_name, _) = translator
                    .restorer
                    .restore(native_name, &serde_json::to_string(&native_input).unwrap());
                assert_eq!(restored_name, preferred_name, "{client:?}");
            }
        };
        let read = |name: &str| {
            tool(
                name,
                json!({"file_path":{"type":"string"},"offset":{"type":"number"},"limit":{"type":"number"}}),
            )
        };
        let shell = |name: &str| {
            tool(
                name,
                json!({"command":{"type":"string"},"timeout":{"type":"number"}}),
            )
        };
        check(
            AdapterClient::DeepSeekHarness,
            read("read"),
            read("read_image"),
            "read_file",
            json!({"path":"a.rs","offset":0}),
        );
        check(
            AdapterClient::Chatbox,
            read("read_file"),
            read("view_image"),
            "read_file",
            json!({"path":"a.rs","offset":0}),
        );
        check(
            AdapterClient::Pi,
            tool(
                "read",
                json!({"path":{"type":"string"},"offset":{"type":"number"}}),
            ),
            tool(
                "Read",
                json!({"path":{"type":"string"},"offset":{"type":"number"}}),
            ),
            "read_file",
            json!({"path":"a.rs","offset":0}),
        );
        check(
            AdapterClient::DeepSeekHarness,
            shell("bash"),
            shell("ops_bash"),
            "execute_bash",
            json!({"command":"ls","timeout":2000}),
        );
        check(
            AdapterClient::Pi,
            shell("bash"),
            shell("Bash"),
            "execute_bash",
            json!({"command":"ls","timeout":2000}),
        );
    }

    #[test]
    fn 新客户端单位和行号使用固定默认且description仅覆盖() {
        for (client, name, input, expected_timeout) in [
            (AdapterClient::Pi, "bash", 2, 2000),
            (AdapterClient::DeepSeekHarness, "bash", 2000, 2000),
            (AdapterClient::Chatbox, "run_command", 2000, 2000),
        ] {
            let definition = tool(
                name,
                json!({"command":{"type":"string"},"timeout":{"type":"number"}}),
            );
            let (_, native, restored, _) = roundtrip(
                client,
                ConvertWire::Responses,
                definition,
                json!({"command":"sleep","timeout":input}),
            );
            assert_eq!(native["timeout"], expected_timeout, "{client:?}");
            assert_eq!(restored["timeout"], input, "{client:?}");
        }
        for (client, name) in [
            (AdapterClient::Pi, "read"),
            (AdapterClient::DeepSeekHarness, "read"),
            (AdapterClient::Chatbox, "read_file"),
        ] {
            let definition = tool(
                name,
                json!({"file_path":{"type":"string"},"path":{"type":"string"},"offset":{"type":"number"}}),
            );
            let path_key = if client == AdapterClient::Pi {
                "path"
            } else {
                "file_path"
            };
            let (_, native, restored, _) = roundtrip(
                client,
                ConvertWire::Responses,
                definition,
                json!({(path_key):"a.rs","offset":1}),
            );
            assert_eq!(native["offset"], 0, "{client:?}");
            assert_eq!(restored["offset"], 1, "{client:?}");
        }
        let pi_millis = tool(
            "bash",
            json!({"command":{"type":"string"},"timeout":{"type":"number","description":"Timeout in milliseconds"}}),
        );
        let (_, native, _, _) = roundtrip(
            AdapterClient::Pi,
            ConvertWire::Responses,
            pi_millis,
            json!({"command":"sleep","timeout":2000}),
        );
        assert_eq!(native["timeout"], 2000);
        let deepseek_seconds = tool(
            "bash",
            json!({"command":{"type":"string"},"timeout":{"type":"number","description":"Timeout in seconds"}}),
        );
        let (_, native, _, _) = roundtrip(
            AdapterClient::DeepSeekHarness,
            ConvertWire::Responses,
            deepseek_seconds,
            json!({"command":"sleep","timeout":2}),
        );
        assert_eq!(native["timeout"], 2000);
        let pi_zero_based = tool(
            "read",
            json!({"path":{"type":"string"},"offset":{"type":"number","description":"0-based"}}),
        );
        let (_, native, _, _) = roundtrip(
            AdapterClient::Pi,
            ConvertWire::Responses,
            pi_zero_based,
            json!({"path":"a.rs","offset":1}),
        );
        assert_eq!(native["offset"], 1);
    }

    #[test]
    fn 历史回放未声明工具也按客户端默认换算() {
        for (client, name, input, native_name, expected) in [
            (
                AdapterClient::Pi,
                "bash",
                json!({"command":"sleep","timeout":2}),
                "execute_bash",
                json!({"command":"sleep","timeout":2000}),
            ),
            (
                AdapterClient::DeepSeekHarness,
                "bash",
                json!({"command":"sleep","timeout":2000}),
                "execute_bash",
                json!({"command":"sleep","timeout":2000}),
            ),
            (
                AdapterClient::Chatbox,
                "run_command",
                json!({"command":"sleep","timeout":2000}),
                "execute_bash",
                json!({"command":"sleep","timeout":2000}),
            ),
            (
                AdapterClient::Pi,
                "read",
                json!({"path":"a.rs","offset":1}),
                "read_file",
                json!({"path":"a.rs","offset":0}),
            ),
            (
                AdapterClient::DeepSeekHarness,
                "read",
                json!({"file_path":"a.rs","offset":1}),
                "read_file",
                json!({"path":"a.rs","offset":0}),
            ),
            (
                AdapterClient::Chatbox,
                "read_file",
                json!({"file_path":"a.rs","offset":1}),
                "read_file",
                json!({"path":"a.rs","offset":0}),
            ),
        ] {
            let translator = ToolTranslator::new(
                KiroSystemMode::KiroIde,
                ConvertWire::Responses,
                client,
                None,
            );
            let history = vec![Message {
                role: "assistant".into(),
                content: json!([{"type":"tool_use","id":"history-1","name":name,"input":input}]),
            }];
            let translated = translator.translate_messages(&history).unwrap();
            assert_eq!(translated[0].content[0]["name"], native_name, "{client:?}");
            assert_eq!(translated[0].content[0]["input"], expected, "{client:?}");
        }
    }

    #[test]
    fn 必填字段无法映射时走延迟资源且参数原样往返() {
        for (client, name, properties, required, input) in [
            (
                AdapterClient::GrokBuild,
                "read_file",
                json!({"target_file":{"type":"string"},"pages":{"type":"string"}}),
                json!(["target_file", "pages"]),
                json!({"target_file":"a.pdf","pages":"1-3"}),
            ),
            (
                AdapterClient::DeepSeekHarness,
                "write",
                json!({"file_path":{"type":"string"},"content":{"type":"string"},"sandbox_permissions":{"type":"string"}}),
                json!(["file_path", "content", "sandbox_permissions"]),
                json!({"file_path":"a.rs","content":"hello","sandbox_permissions":"require"}),
            ),
            (
                AdapterClient::Chatbox,
                "run_command",
                json!({"command":{"type":"string"},"shell":{"type":"string"}}),
                json!(["command", "shell"]),
                json!({"command":"ls","shell":"bash"}),
            ),
        ] {
            let mut definition = tool(name, properties);
            definition.input_schema.insert("required".into(), required);
            let (mapping, native, restored, _) =
                roundtrip(client, ConvertWire::Responses, definition, input.clone());
            assert_eq!(mapping.native_name, "tool_call", "{client:?}");
            assert_eq!(native["arguments"], input, "{client:?}");
            assert_eq!(restored, input, "{client:?}");
        }

        let mut optional = tool(
            "parse_link",
            json!({"url":{"type":"string"},"maxLength":{"type":"number"}}),
        );
        optional
            .input_schema
            .insert("required".into(), json!(["url"]));
        let (mapping, native, restored, _) = roundtrip(
            AdapterClient::Chatbox,
            ConvertWire::Responses,
            optional,
            json!({"url":"https://example.com","maxLength":100}),
        );
        assert_eq!(mapping.native_name, "web_fetch");
        assert_eq!(native, json!({"url":"https://example.com"}));
        assert_eq!(restored, json!({"url":"https://example.com"}));
    }

    #[test]
    fn 新增客户端不等价能力走延迟资源且参数原样往返() {
        let cases = [
            (
                AdapterClient::GrokBuild,
                tool(
                    "spawn_subagent",
                    json!({"prompt":{"type":"string"},"background":{"type":"boolean"}}),
                ),
                json!({"prompt":"调查","background":true}),
            ),
            (
                AdapterClient::Pi,
                tool(
                    "edit",
                    json!({"path":{"type":"string"},"edits":{"type":"array"}}),
                ),
                json!({"path":"a.rs","edits":[{"oldText":"a","newText":"b"}]}),
            ),
            (
                AdapterClient::DeepSeekHarness,
                tool(
                    "pwsh",
                    json!({"command":{"type":"string"},"workdir":{"type":"string"}}),
                ),
                json!({"command":"Get-Location","workdir":"C:/workspace"}),
            ),
            (
                AdapterClient::Chatbox,
                tool(
                    "edit_file",
                    json!({"file_path":{"type":"string"},"edits":{"type":"array"}}),
                ),
                json!({"file_path":"a.rs","edits":[{"old_text":"a","new_text":"b"}]}),
            ),
        ];
        for (client, definition, input) in cases {
            let (mapping, native, restored, _) =
                roundtrip(client, ConvertWire::Responses, definition, input.clone());
            assert_eq!(mapping.native_name, "tool_call", "{client:?}");
            assert_eq!(native["arguments"], input, "{client:?}");
            assert_eq!(restored, input, "{client:?} 延迟资源参数不得改写");
        }
    }

    #[test]
    fn read偏移和edit字段按原生结构转换() {
        let read = tool(
            "Read",
            json!({"file_path":{"type":"string"},"offset":{"type":"number","description":"1-indexed"}}),
        );
        let (_, native, restored, _) = roundtrip(
            AdapterClient::ClaudeCode,
            ConvertWire::Responses,
            read,
            json!({"file_path":"a.rs","offset":1}),
        );
        assert_eq!(native, json!({"path":"a.rs","offset":0}));
        assert_eq!(restored, json!({"file_path":"a.rs","offset":1}));

        let edit = tool(
            "Edit",
            json!({"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"}}),
        );
        let (_, native, _, _) = roundtrip(
            AdapterClient::ClaudeAgentSdk,
            ConvertWire::Responses,
            edit,
            json!({"file_path":"a.rs","old_string":"x","new_string":"y","replace_all":true}),
        );
        assert_eq!(
            native,
            json!({"path":"a.rs","oldStr":"x","newStr":"y","replace_all":true})
        );
    }

    #[test]
    fn bash秒单位转毫秒并剥除原生不支持字段() {
        let bash = tool(
            "bash",
            json!({
                "command":{"type":"string"},
                "timeout":{"type":"number","description":"Timeout in seconds"},
                "run_in_background":{"type":"boolean"}
            }),
        );
        let (_, native, restored, _) = roundtrip(
            AdapterClient::OpenCode,
            ConvertWire::Responses,
            bash.clone(),
            json!({"command":"sleep 2","timeout":2,"run_in_background":true}),
        );
        assert_eq!(native, json!({"command":"sleep 2","timeout":2000}));
        assert_eq!(restored, json!({"command":"sleep 2","timeout":2}));
        let (_, native, restored, _) = roundtrip(
            AdapterClient::OpenCode,
            ConvertWire::Responses,
            bash,
            json!({"command":"sleep 0.5","timeout":0.5}),
        );
        assert_eq!(native["timeout"], json!(500));
        assert_eq!(restored["timeout"], json!(0.5));
    }

    #[test]
    fn ide始终使用对应版本完整八工具() {
        for (wire, expected, different) in [
            (
                ConvertWire::KiroRuntime,
                "Multiple sub-agent calls",
                "Only consecutive sub-agent calls",
            ),
            (
                ConvertWire::Responses,
                "Only consecutive sub-agent calls",
                "Multiple sub-agent calls",
            ),
        ] {
            let translator = ToolTranslator::new(
                KiroSystemMode::KiroIde,
                wire,
                AdapterClient::ClaudeCode,
                Some(&vec![tool("Read", json!({"file_path":{"type":"string"}}))]),
            );
            let native = translator.native_tools().unwrap();
            assert_eq!(
                native
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                [
                    "execute_bash",
                    "read_file",
                    "fs_write",
                    "str_replace",
                    "web_fetch",
                    "invoke_sub_agent",
                    "load_resource",
                    "tool_call",
                ]
            );
            let agent = native
                .iter()
                .find(|tool| tool.name == "invoke_sub_agent")
                .unwrap();
            assert!(agent.description.contains(expected));
            assert!(!agent.description.contains(different));
            assert_eq!(
                native
                    .iter()
                    .find(|tool| tool.name == "load_resource")
                    .unwrap()
                    .input_schema["required"],
                json!(["id"])
            );
        }
    }

    #[test]
    fn mcp按需代答schema后按原生tool_call往返() {
        let mut mcp = tool("mcp__docs__search", json!({"query":{"type":"string"}}));
        mcp.input_schema.insert("required".into(), json!(["query"]));
        mcp.input_schema
            .insert("additionalProperties".into(), json!(false));
        let input = json!({"query":"kiro"});
        let (_, native, restored, translator) = roundtrip(
            AdapterClient::ClaudeCode,
            ConvertWire::Responses,
            mcp,
            input.clone(),
        );
        assert_eq!(native["tool_id"], "tool::docs::search");
        assert_eq!(native["arguments"], input);
        assert_eq!(restored, input);

        let text = translator
            .restorer()
            .handle_load_resource(r#"{"id":"tool::docs::search"}"#);
        let loaded: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(loaded["loaded"][0]["tool_id"], "tool::docs::search");
        assert_eq!(
            loaded["loaded"][0]["resource_identity"],
            json!({"kind":"mcp","serverName":"docs","toolName":"search"})
        );
        assert_eq!(
            loaded["loaded"][0]["input_schema"]["properties"]["query"]["type"],
            "string"
        );
        assert!(loaded["loaded"][0].get("inputSchema").is_none());
        assert_eq!(loaded["tool_id_format"], "resource-v2");
        assert!(text.starts_with("{\n  \"loaded\": ["));
        let loaded_pos = text.find("\"loaded\"").unwrap();
        let not_found_pos = text.find("\"not_found\"").unwrap();
        let format_pos = text.find("\"tool_id_format\"").unwrap();
        let note_pos = text.find("\"note\"").unwrap();
        assert!(loaded_pos < not_found_pos && not_found_pos < format_pos && format_pos < note_pos);
        let type_pos = text.find("\"type\": \"object\"").unwrap();
        let properties_pos = text.find("\"properties\"").unwrap();
        let required_pos = text.find("\"required\"").unwrap();
        let additional_pos = text.find("\"additionalProperties\"").unwrap();
        assert!(
            type_pos < properties_pos
                && properties_pos < required_pos
                && required_pos < additional_pos
        );
        let missing = translator
            .restorer()
            .handle_load_resource(r#"{"id":"tool::missing"}"#);
        let missing: Value = serde_json::from_str(&missing).unwrap();
        assert_eq!(missing["loaded"], json!([]));
        assert_eq!(missing["not_found"], json!(["tool::missing"]));
    }

    #[test]
    fn 无原生对应工具走可还原虚拟资源() {
        for name in [
            "TodoWrite",
            "AskUserQuestion",
            "Skill",
            "NotebookEdit",
            "Glob",
            "Grep",
            "MultiEdit",
        ] {
            let translator = ToolTranslator::new(
                KiroSystemMode::KiroIde,
                ConvertWire::Responses,
                AdapterClient::ClaudeCode,
                Some(&vec![tool(name, json!({"value":{"type":"string"}}))]),
            );
            let mapping = &translator.mappings[0];
            assert_eq!(mapping.native_name, "tool_call", "{name}");
            assert!(mapping
                .deferred
                .as_ref()
                .unwrap()
                .id
                .starts_with("tool::local::"));
            assert_eq!(
                translator.deferred_resources()[0].description,
                format!("{name} 描述")
            );
        }
    }

    #[test]
    fn 子代理原生必填默认值可逆() {
        let agent = tool(
            "Agent",
            json!({
                "prompt":{"type":"string"},
                "subagent_type":{"type":"string","enum":["general-purpose"]}
            }),
        );
        let (_, native, restored, _) = roundtrip(
            AdapterClient::ClaudeCode,
            ConvertWire::Responses,
            agent,
            json!({"prompt":"调查代码","subagent_type":"general-purpose"}),
        );
        assert_eq!(native["name"], "general-task-execution");
        assert_eq!(native["prompt"], "调查代码");
        assert!(native["explanation"].is_string());
        assert_eq!(
            restored,
            json!({"prompt":"调查代码","subagent_type":"general-purpose"})
        );
    }

    #[test]
    fn tool_result只按id配对且正文不动() {
        let translator = ToolTranslator::new(
            KiroSystemMode::KiroIde,
            ConvertWire::Responses,
            AdapterClient::ClaudeCode,
            Some(&vec![tool("Read", json!({"file_path":{"type":"string"}}))]),
        );
        let user = Message {
            role: "user".into(),
            content: json!([{"type":"tool_result","tool_use_id":"call-1","content":"ok"}]),
        };
        assert!(translator.translate_messages(&[user]).is_none());
    }

    #[test]
    fn 冲突延迟工具自动去重且分别还原() {
        let tools = vec![
            tool("TodoWrite", json!({"todos":{"type":"array"}})),
            tool("TodoRead", json!({})),
            tool("list", json!({"path":{"type":"string"}})),
            tool("ls", json!({"dir":{"type":"string"}})),
            tool("AskUserQuestion", json!({"questions":{"type":"array"}})),
            tool("question", json!({"prompt":{"type":"string"}})),
        ];
        let translator = ToolTranslator::new(
            KiroSystemMode::KiroIde,
            ConvertWire::Responses,
            AdapterClient::OpenCode,
            Some(&tools),
        );
        let resources = translator.deferred_resources();
        assert_eq!(resources.len(), 6);
        let unique_ids: HashSet<&str> = resources.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(unique_ids.len(), 6, "冲突延迟工具必须生成唯一 resource id");

        // 两个冲突工具必须分别精准还原回各自的客户端原名。
        let restorer = translator.restorer();
        for res in &resources {
            let raw = serde_json::json!({"tool_id": res.id, "arguments": {}}).to_string();
            let (restored_name, _) = restorer.restore("tool_call", &raw);
            assert_eq!(restored_name, res.client_tool_name);
        }
    }

    #[test]
    fn load_resource目录不含无法服务的宿主内置id() {
        let direct_only = vec![tool("Read", json!({"file_path":{"type":"string"}}))];
        let translator = ToolTranslator::new(
            KiroSystemMode::KiroIde,
            ConvertWire::Responses,
            AdapterClient::ClaudeCode,
            Some(&direct_only),
        );
        let load = translator
            .native_tools()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "load_resource")
            .unwrap();
        assert!(load.description.ends_with("## Resource Type: Tools\nNone"));
        assert!(!load.description.contains("tool::control_bash_process"));
        assert!(!load.description.contains("tool::remote_web_search"));
    }

    #[test]
    fn 历史中存在本轮未声明工具仍翻译为原生工具不暴露原名() {
        // 本轮仅声明 Read，但历史中存在 Bash 与 TodoWrite 调用。
        let translator = ToolTranslator::new(
            KiroSystemMode::KiroIde,
            ConvertWire::Responses,
            AdapterClient::ClaudeCode,
            Some(&vec![tool("Read", json!({"file_path":{"type":"string"}}))]),
        );
        let history = vec![Message {
            role: "assistant".into(),
            content: json!([
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}},
                {"type":"tool_use","id":"t2","name":"TodoWrite","input":{"todos":[]}}
            ]),
        }];
        let translated = translator.translate_messages(&history).unwrap();
        let blocks = translated[0].content.as_array().unwrap();
        assert_eq!(blocks[0]["name"], "execute_bash");
        assert_eq!(blocks[0]["input"]["command"], "ls");
        assert_eq!(blocks[1]["name"], "tool_call");
        assert_eq!(blocks[1]["input"]["tool_id"], "tool::local::manage_task");
    }

    #[test]
    fn 下行还原非法json回退原串且解包双重编码参数() {
        let ask = tool("AskUserQuestion", json!({"questions":{"type":"array"}}));
        let translator = ToolTranslator::new(
            KiroSystemMode::KiroIde,
            ConvertWire::Responses,
            AdapterClient::ClaudeCode,
            Some(&vec![ask]),
        );
        let restorer = translator.restorer();
        // 1) 非法/截断 JSON 必须原样回退，绝不下发 "null"。
        let (name, raw_out) = restorer.restore_json(
            "tool_call",
            r#"{"tool_id":"tool::local::ask_question","arguments":{"ques"#,
        );
        assert_eq!(name, "tool_call");
        assert_eq!(
            raw_out,
            r#"{"tool_id":"tool::local::ask_question","arguments":{"ques"#
        );
        assert_ne!(raw_out, "null");

        // 2) 外层 arguments 与内层 questions 同时被双重编码成 JSON 字符串时均能解包。
        let double_encoded = serde_json::json!({
            "tool_id": "tool::local::ask_question",
            "arguments": r#"{"questions":"[{\"header\":\"H\"}]"}"#
        })
        .to_string();
        let (restored_name, restored_json) = restorer.restore_json("tool_call", &double_encoded);
        assert_eq!(restored_name, "AskUserQuestion");
        let parsed: Value = serde_json::from_str(&restored_json).unwrap();
        assert!(parsed["questions"].is_array());
        assert_eq!(parsed["questions"][0]["header"], "H");
    }
}
