//! 一家客户端一个翻译器:每家的知识(名字、识别判据、工具方言、专属规则、标题模板)只写在
//! 它自己的文件里,公共规则由 trait 的默认实现提供。
//!
//! # 链怎么走
//!
//! 请求进来先走识别链(`chain`):有序的环,第一环认领即停;认出但不支持的客户端
//! (Copilot)认领后到此为止,后面的环不再问。system 认不出时再按工具形状认一次
//! (算法在 `tool_shape`,签名表在各家文件里)。认领之后,这家客户端的一切知识都从它的
//! 翻译器取:工具方言、原生工具优先顺序、read 的 offset 基准、专属 system 规则与 system
//! 去留、标题请求模板。
//!
//! # 加一家新客户端要做的几件事
//!
//! 1. 在 `AdapterClient` 枚举里加一个变体(`client_adapter/mod.rs`);
//! 2. 新建 `clients/<名字>.rs`:一个空 struct + `impl ClientTranslator`,至少实现
//!    `client()` 与 `name()`(`name()` 同时是日志名与账号 `kiro_client_allowlist` 里写的名字);
//! 3. 在 `ALL` 里登记(顺序 = 白名单默认顺序),需要工具形状识别就进 `TOOL_SHAPE_TRANSLATORS`,
//!    需要标题改写就进 `TITLE_TRANSLATORS`(各家模板展开后的顺序 = 匹配顺序);
//! 4. 要让识别链认得它:在它自己的文件里写判据函数,在 `chain.rs` 的 `CHAIN` 里插一环
//!    (位置即优先级,判据函数定义在那家自己的文件里);
//! 5. 这家与公共规则不同的地方,覆盖对应的 trait 方法(`dialect` / `direct_tool_priority` /
//!    `read_offset_delta` / `timeout_factor` / `system_handling` / `system_rules` /
//!    `title_templates` / `deferred_tool_name` / `fallback_tool_description`);
//!    与公共规则一致的地方什么都不用写。
//!
//! # 公共规则(所有翻译器共同遵守)
//!
//! - 上游系统位置只放 Kiro 自己的系统块,客户端 system 不进这个位置
//!   (实施:`client_adapter/profile.rs` 的画像渲染 + `converter`);
//! - 会话 ID / 亲和按原始请求算,翻译不影响(实施:`converter/clients` 模块文档与调用点);
//! - 对不上原生工具的能力走延迟资源,参数原样往返(实施:`client_adapter/tools.rs`);
//! - 链上没人认领:无工具且无 system 的纯对话放行,其余拒绝(实施:`client_adapter/mod.rs::authorize`);
//! - 认不出的客户端 system 去留看全局 `client_system_policy`
//!   (实施:`gw_core::clients::ClientSystemPolicy`);
//! - 工具形状识别的排除前缀 Kilo / Codex / Cursor / Copilot(实施:`client_adapter/mod.rs`);
//! - 通用 system 清理规则 `KIRO_DEFAULT_RULES` 对所有客户端生效(实施:`client_adapter/profile.rs`)。

use gw_core::prompt_rewrite::StaticRule;

use super::title::TitleOutput;
use super::tools::Capability;
use super::AdapterClient;
use crate::anthropic_types::MessagesRequest;

pub(crate) struct Signature {
    pub(crate) name: &'static str,
    pub(crate) params: &'static [&'static str],
}

pub(crate) const fn sig(name: &'static str, params: &'static [&'static str]) -> Signature {
    Signature { name, params }
}

pub(crate) mod chatbox;
pub(crate) mod chain;
pub(crate) mod claude_agent_sdk;
pub(crate) mod claude_code;
pub(crate) mod deepseek_harness;
pub(crate) mod grok_build;
pub(crate) mod omp;
pub(crate) mod opencode;
pub(crate) mod pi;
pub(crate) mod traecode;
pub(crate) mod zcode;

/// 客户端 system 的去留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemHandling {
    /// 经通用清理(加这家专属规则)后保留。
    CleanAndKeep,
    /// 一律不发上游(全局设定 `client_system_policy=keep` 也不豁免)。
    AlwaysDrop,
}

/// 一家客户端的翻译器。
///
/// 默认实现 = 公共规则;翻译器只覆盖自己与公共规则不同的地方。
pub(crate) trait ClientTranslator: Sync {
    /// 这家客户端。
    fn client(&self) -> AdapterClient;
    /// 日志名,也是账号 `kiro_client_allowlist` 里写的名字。
    fn name(&self) -> &'static str;
    /// 工具形状签名(可多代);默认空 = 不参与工具形状识别。
    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        &[]
    }
    /// 工具形状识别里**必须命中**的工具名(各自至少命中一个同名签名项);默认空 = 没有额外要求。
    ///
    /// 给「内置工具少、名字和参数名又很通用」的客户端用:只凭通用工具凑够公共门槛的工具面
    /// 不能算数,必须连它独有的那个形状一起对上(见 `pi.rs`)。只会让识别更严,不会更松。
    fn tool_shape_required(&self) -> &'static [&'static str] {
        &[]
    }
    /// 工具方言:客户端工具名 → 能力。
    fn dialect(&self, tool_name: &str) -> Option<Capability>;
    /// 多个客户端工具对应同一个原生工具时的优先顺序。
    fn direct_tool_priority(&self) -> &'static [&'static str];
    /// read 工具 offset 的默认基准差。
    fn read_offset_delta(&self) -> i64 {
        1
    }
    /// schema 没写明单位时 timeout 按毫秒算的倍数(1 = 原样,1000 = 秒)。
    fn timeout_factor(&self) -> i64 {
        1
    }
    /// 客户端 system 的去留;默认清理后保留。
    fn system_handling(&self) -> SystemHandling {
        SystemHandling::CleanAndKeep
    }
    /// 通用清理规则之外,这家专属的规则(规则表 + tag);默认没有。
    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        None
    }
    /// 这家属于哪一族(工具面相同、方言共用的算一族;识别分歧日志据此不把族内分歧算成分歧)。
    /// 默认各自成族。
    fn family(&self) -> AdapterClient {
        self.client()
    }
    /// 这家的标题请求模板;默认没有(不参与标题改写)。
    fn title_templates(&self) -> &'static [TitleTemplate] {
        &[]
    }
    /// 走延迟资源的非 MCP 工具,资源 ID 末段用什么名字;默认 `None` = 公共规则
    /// (按能力取虚拟名,否则按公共名表,再否则取工具名的哈希)。
    /// 系统提示里按客户端工具名讲用法、工具定义又不带描述的客户端,覆盖成工具名本身。
    fn deferred_tool_name(&self, _tool_name: &str) -> Option<String> {
        None
    }
    /// 客户端没给工具描述时,延迟资源用的说明;默认 `None` = 保持为空。
    fn fallback_tool_description(&self, _tool_name: &str) -> Option<String> {
        None
    }
}

/// 全部翻译器,顺序固定(与 [`supported_client_names`]、账号白名单的默认顺序一致)。
pub(crate) static ALL: &[&dyn ClientTranslator] = &[
    &claude_code::ClaudeCode,
    &claude_agent_sdk::ClaudeAgentSdk,
    &opencode::OpenCode,
    &traecode::TraeCode,
    &zcode::ZCode,
    &grok_build::GrokBuild,
    &pi::Pi,
    &deepseek_harness::DeepSeekHarness,
    &chatbox::Chatbox,
    &omp::Omp,
];

/// 一条标题请求模板:识别 + 附加条件 + 抽取第一条消息 + 回包格式。
pub(crate) struct TitleTemplate {
    /// 模板名(日志与对照表用)。
    pub(crate) name: &'static str,
    /// 识别:只看提示词本身(system 已 trim),不碰用户内容。
    pub(crate) detect: fn(&MessagesRequest, &str) -> bool,
    /// 识别通过后的附加条件;不满足则不改写,且不再问后面的模板。
    pub(crate) accepts: Option<fn(&MessagesRequest) -> bool>,
    /// 抽取第一条消息;抽不出(结构不符 / 空)返回 `None` → 不改写。
    pub(crate) first_message: fn(&MessagesRequest) -> Option<String>,
    /// 原客户端要求的回包格式。
    pub(crate) output: TitleOutput,
}

/// 参与标题改写的翻译器;各家模板展开后的顺序即匹配顺序
/// (与改动前 `title.rs` 的 `TEMPLATES` 一致)。
pub(crate) static TITLE_TRANSLATORS: &[&dyn ClientTranslator] = &[
    &opencode::OpenCode,
    &deepseek_harness::DeepSeekHarness,
    &claude_code::ClaudeCode,
    &claude_agent_sdk::ClaudeAgentSdk,
    &zcode::ZCode,
    &chatbox::Chatbox,
];

/// 参与工具形状识别的翻译器;顺序即聚合顺序(与改动前的 `SIGNATURE_TABLE` 一致)。
pub(crate) static TOOL_SHAPE_TRANSLATORS: &[&dyn ClientTranslator] = &[
    &opencode::OpenCode,
    &claude_code::ClaudeCode,
    &deepseek_harness::DeepSeekHarness,
    &omp::Omp,
    &pi::Pi,
];

/// 这家客户端的翻译器;`Unknown` 没有翻译器。
pub(crate) fn translator_of(client: AdapterClient) -> Option<&'static dyn ClientTranslator> {
    ALL.iter().copied().find(|translator| translator.client() == client)
}

/// 识别分歧日志用:这家属于哪一族;`Unknown` 没有翻译器,自己成一族。
pub(crate) fn family_of(client: AdapterClient) -> AdapterClient {
    translator_of(client).map_or(client, |translator| translator.family())
}

/// 账号 `kiro_client_allowlist` 里写的名字 → 客户端;不认识的名称返回 `None`。
pub(crate) fn client_of_name(name: &str) -> Option<AdapterClient> {
    ALL.iter()
        .find(|translator| translator.name() == name)
        .map(|translator| translator.client())
}

/// 默认白名单。Chatbox 保留识别能力，用于拦截。
pub(crate) fn supported_client_names() -> Vec<&'static str> {
    ALL.iter()
        .filter(|translator| translator.client() != AdapterClient::Chatbox)
        .map(|translator| translator.name())
        .collect()
}
