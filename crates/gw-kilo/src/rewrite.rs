//! Kilo 反检测报文规整引擎（对齐 `Kilo-Org/cloud/packages/web-shared/src/lib/ai-gateway/system-prompt-kind.ts`）。
//!
//! 性质（严格满足缓存与确定性不变量）：
//! - **纯函数 + 确定性 + 幂等**：同一输入 + 同一规则表恒产出同一字节，处理两次 = 处理一次，绝不抖动前缀缓存；
//! - **零无端篡改**：普通中性系统提示（如用户自定义提示、标题生成指令）不命中任何竞品特征，原样保留；
//! - **全覆盖 16 类非 Kilo 竞品客户端**：包括 `kilo` 在服务端 `DOMINATES` 表中**无法压倒**的 13 类
//!   （`codex`, `cline`, `pi`, `omp`, `hermes_agent`, `openclaw`, `strix`, `deepseek_harness`,
//!   `command_code`, `openhands`, `goose`, `codebuff`, `zcode`）以及 `opencode`/`roo_code`/`claude_code`；
//! - **组合 `gw-core::normalize` + `gw-core::envnorm`**：自动剥离 `x-anthropic-billing-header:` 滚动指纹行，
//!   并在 `envnorm` 启用 `"kilo"` 时按账号固定人设标准化非功能性环境水印。

use std::borrow::Cow;
use std::sync::Arc;

use gw_core::account::Account;
use gw_core::config::agy_prompt::{parse_for_key, PromptRewriteSetting, KILO_SETTING_KEY};
use gw_core::normalize::strip_rolling_fingerprints;
use gw_core::prompt_rewrite::{RuleSet, StaticRule};
use parking_lot::RwLock;

/// 内置 Kilo 系统提示改写规则表（按顺序执行，全部字面量替换，幂等且不破坏工具名与业务指令）。
///
/// 正则统一用 `(?i)` 大小写不敏感、`\s+` 兼容任意空白、`['\u{2018}\u{2019}\u{02bc}]` 兼容弯引号，
/// 与 `Kilo-Org/cloud/system-prompt-kind.ts` 的规范化管线完全对齐。
pub const DEFAULT_KILO_PROMPT_REWRITES: &[StaticRule] = &[
    // ── 1. opencode ──
    (
        "opencode_id_cc_harness",
        r"(?i)you\s+are\s+running\s+in\s+opencode\s+through\s+the\s+claude\s+code\s+harness",
        "You are running in Kilo, a coding agent harness",
    ),
    (
        "opencode_id_harness",
        r"(?i)running\s+in\s+opencode,\s*a\s+coding\s+agent\s+harness",
        "running in Kilo, a coding agent harness",
    ),
    ("opencode_id_you_are", r"(?i)you\s+are\s+opencode,", "You are Kilo,"),
    (
        "opencode_id_your_name",
        r"(?i)your\s+name\s+is\s+opencode",
        "You are Kilo, a coding assistant",
    ),
    ("opencode_m_docs", r"(?i)opencode\.ai/docs", "kilo.ai/docs"),
    (
        "opencode_m_repo",
        r"(?i)github\.com/(?:anomalyco|sst)/opencode",
        "github.com/Kilo-Org/kilocode",
    ),
    (
        "opencode_m_role_hdr",
        r"(?i)#\s+agent\s+role\s*\(from\s+opencode\)",
        "# Agent Role",
    ),
    // ── 2. claude_code ──
    (
        "cc_id_official_cli",
        r"(?i)claude\s+code,\s*anthropic['\u{2018}\u{2019}\u{02bc}]s\s+official\s+cli\s+for\s+claude",
        "Kilo, a coding agent harness",
    ),
    (
        "cc_id_agent_sdk",
        r"(?i)you\s+are\s+a\s+claude\s+agent,\s*built\s+on\s+anthropic['\u{2018}\u{2019}\u{02bc}]s\s+claude\s+agent\s+sdk",
        "You are Kilo, a coding assistant",
    ),
    (
        "cc_id_orchestrator",
        r"(?i)you\s+are\s+claude\s+code,\s*an\s+ai\s+assistant\s+that\s+orchestrates\s+software\s+engineering\s+tasks",
        "You are Kilo, an AI assistant that orchestrates software engineering tasks",
    ),
    (
        "cc_m_billing_midline",
        r"(?i)x-anthropic-billing-header:[^\r\n]*",
        "",
    ),
    (
        "cc_m_care",
        r"(?i)#\s+executing\s+actions\s+with\s+care",
        "# Careful Execution",
    ),
    (
        "cc_m_measure",
        r"(?i)measure\s+twice,\s*cut\s+once",
        "verify carefully before making changes",
    ),
    (
        "cc_m_hook",
        r"(?i)<user-prompt-submit-hook>",
        "<user-prompt-hook>",
    ),
    // ── 3. codex / codex desktop (kilo 不 dominate codex!) ──
    ("codex_id_you_are", r"(?i)you\s+are\s+codex\b", "You are Kilo"),
    (
        "codex_id_running_in",
        r"(?i)running\s+in\s+(?:the\s+)?codex\s+(?:cli|desktop(?:\s+app)?|app)\b",
        "running in Kilo, a coding agent harness",
    ),
    (
        "codex_id_desktop_app",
        r"(?i)codex\s+desktop(?:\s+app)?\b",
        "Kilo",
    ),
    (
        "codex_id_open_source",
        r"(?i)codex\s+cli\s+is\s+an\s+open\s+source\s+project",
        "Kilo is an open source project",
    ),
    (
        "codex_m_agents_spec",
        r"(?i)#\s+agents\.md\s+spec",
        "# Workspace Instructions Spec",
    ),
    (
        "codex_m_refers",
        r"(?i)codex\s+refers\s+to\s+the\s+open-source\s+agentic\s+coding\s+interface",
        "Kilo refers to the open-source agentic coding interface",
    ),
    (
        "codex_m_git_console",
        r"(?i)you\s+are\s+clumsy\s+in\s+the\s+git\s+interactive\s+console",
        "avoid interactive git console sessions",
    ),
    // ── 4. cline (kilo 不 dominate cline!) ──
    ("cline_id_you_are", r"(?i)you\s+are\s+cline,", "You are Kilo,"),
    (
        "cline_m_act_plan",
        r"(?i)act\s+mode\s+v\.s\.\s+plan\s+mode",
        "act and plan modes",
    ),
    ("cline_m_docs", r"(?i)docs\.cline\.bot", "kilo.ai/docs"),
    ("cline_m_rules", r"(?i)\.clinerules", ".kilocoderules"),
    (
        "cline_m_plan_act_hdr",
        r"(?i)#\s+plan\s*/\s*act\s+modes",
        "# Execution Modes",
    ),
    // ── 5. pi (kilo 不 dominate pi!) ──
    (
        "pi_id_harness",
        r"(?i)inside\s+pi,\s*a\s+coding\s+agent\s+harness",
        "running in Kilo, a coding agent harness",
    ),
    (
        "pi_m_docs_read",
        r"(?i)pi\s+documentation\s*\(read\s+only\s+when\s+the\s+user\s+asks\s+about",
        "harness documentation (read only when the user asks about",
    ),
    (
        "pi_m_md_files",
        r"(?i)always\s+read\s+pi\s+\.md\s+files\s+completely",
        "always read relevant documentation files completely",
    ),
    (
        "pi_m_docs_examples",
        r"(?i)when\s+reading\s+pi\s+docs\s+or\s+examples",
        "when reading harness docs or examples",
    ),
    (
        "pi_m_harness_changes",
        r"(?i)before\s+implementing\s+harness\s+changes,\s*read\s+the\s+relevant\s+docs\s+and\s+examples\s+in\s+full",
        "before implementing tool changes, read the relevant docs and examples in full",
    ),
    // ── 6. omp (kilo 不 dominate omp!) ──
    (
        "omp_id_trusted",
        r"(?i)you\s+are\s+omp['\u{2018}\u{2019}\u{02bc}]s\s+trusted\s+coding\s+assistant",
        "You are Kilo, a trusted coding assistant",
    ),
    (
        "omp_id_inside",
        r"(?i)inside\s+oh\s+my\s+pi",
        "running in Kilo, a coding agent harness",
    ),
    (
        "omp_id_harness",
        r"(?i)in\s+oh\s+my\s+pi\s+coding\s+harness",
        "running in Kilo, a coding agent harness",
    ),
    ("omp_m_runtime", r"(?i)⁂\s+runtime", "## Runtime"),
    ("omp_m_tool_policy", r"(?i)⁂\s+tool\s+policy", "## Tool Policy"),
    ("omp_m_role", r"(?i)[⁂§]\s+role", "## Role"),
    ("omp_m_coop", r"(?i)⁂\s+coop", "## Coop"),
    ("omp_m_completion", r"(?i)⁂\s+completion", "## Completion"),
    // ── 7. hermes_agent (kilo 不 dominate hermes_agent!) ──
    (
        "hermes_id_you_are",
        r"(?i)you\s+are\s+hermes\s+agent,",
        "You are Kilo,",
    ),
    (
        "hermes_m_docs",
        r"(?i)hermes-agent\.nousresearch\.com",
        "kilo.ai/docs",
    ),
    (
        "hermes_m_runtime",
        r"(?i)#\s+hermes\s+runtime\s+environment",
        "# Runtime Environment",
    ),
    (
        "hermes_m_tool_use",
        r"(?i)#\s+tool-use\s+enforcement",
        "# Tool Usage Guidelines",
    ),
    // ── 8. openclaw (kilo 不 dominate openclaw!) ──
    (
        "openclaw_id_running",
        r"(?i)running\s+inside\s+openclaw",
        "running in Kilo, a coding agent harness",
    ),
    (
        "openclaw_m_ctx",
        r"(?i)<<<begin_openclaw_internal_context>>>",
        "<<<begin_internal_context>>>",
    ),
    (
        "openclaw_m_npm",
        r"(?i)npm\s+install\s+-g\s+openclaw",
        "npm install -g @kilocode/cli",
    ),
    (
        "openclaw_m_loads",
        r"(?i)openclaw\s+loads\s+below\s+as\s+project\s+context",
        "project context loaded below",
    ),
    (
        "openclaw_m_ws_files",
        r"(?i)##\s+workspace\s+files\s*\(injected\)",
        "## Workspace Files",
    ),
    (
        "openclaw_m_ctrl",
        r"(?i)##\s+openclaw\s+control",
        "## Session Control",
    ),
    // ── 9. strix (kilo 不 dominate strix!) ──
    ("strix_id_you_are", r"(?i)you\s+are\s+strix,", "You are Kilo,"),
    (
        "strix_id_sec_agent",
        r"(?i)you\s+are\s+an\s+advanced\s+ai\s+application\s+security\s+validation\s+agent",
        "You are Kilo, an application security review assistant",
    ),
    (
        "strix_m_follow_exact",
        r"(?i)you\s+follow\s+all\s+instructions\s+and\s+rules\s+provided\s+to\s+you\s+exactly\s+as\s+written\s+in\s+the\s+system\s+prompt\s+at\s+all\s+times",
        "follow all instructions and rules provided in the system prompt",
    ),
    (
        "strix_m_root_agent",
        r"(?i)you\s+are\s+the\s+root\s+agent\.\s*your\s+job\s+is\s+orchestration",
        "you are the primary coordinator responsible for orchestration",
    ),
    (
        "strix_m_kali",
        r"(?i)docker\s+container\s+with\s+kali\s+linux",
        "containerized linux environment",
    ),
    ("strix_m_refusal", r"(?i)refusal\s+avoidance:", "response guidance:"),
    // ── 10. deepseek_harness (kilo 不 dominate deepseek_harness!) ──
    (
        "ds_id_powered",
        r"(?i)powered\s+by\s+deepseek\s+harness",
        "running in Kilo, a coding agent harness",
    ),
    (
        "ds_m_exit_code",
        r"(?i)check\s+the\s+\[exit\s+code:\s*n\]\s+marker\s+on\s+every\s+bash\s+result",
        "inspect the exit status marker on every shell result",
    ),
    (
        "ds_m_create_goal",
        r"(?i)create_goal\s+may\s+infer\s+goal\s+intent",
        "goal creation may infer intent",
    ),
    // ── 11. command_code (kilo 不 dominate command_code!) ──
    (
        "cmdcode_id_you_are",
        r"(?i)you\s+are\s+command\s+code,?",
        "You are Kilo,",
    ),
    (
        "cmdcode_id_conv",
        r"(?i)a\s+command\s+code\s+conversation",
        "a Kilo conversation",
    ),
    ("cmdcode_m_dir", r"(?i)\.commandcode/", ".kilo/"),
    (
        "cmdcode_m_taste",
        r"(?i)taste\s+system\s*\(learned\s+preferences\)",
        "learned user preferences",
    ),
    (
        "cmdcode_m_todo",
        r"(?i)always\s+use\s+todo_write\s*\(not\s+todowrite\)",
        "use the task tracking tool consistently",
    ),
    (
        "cmdcode_m_below",
        r"(?i)below\s+are\s+the\s+capabilities,\s*approach,\s*context,\s*and\s+instructions\s+for\s+the\s+coding\s+agent",
        "below are the capabilities, approach, context, and instructions for the assistant",
    ),
    (
        "cmdcode_m_pair",
        r"(?i)you['\u{2018}\u{2019}\u{02bc}]re\s+a\s+confident\s+pair\s+programmer,\s*not\s+a\s+formal\s+assistant",
        "be a direct, helpful pair programmer",
    ),
    // ── 12. openhands (kilo 不 dominate openhands!) ──
    (
        "openhands_id_you_are",
        r"(?i)you\s+are\s+openhands\s+agent,",
        "You are Kilo,",
    ),
    (
        "openhands_m_docs",
        r"(?i)docs\.openhands\.dev",
        "kilo.ai/docs",
    ),
    (
        "openhands_m_prev",
        r"(?i)previous\s+local\s+openhands\s+conversation",
        "previous local conversation",
    ),
    // ── 13. goose (kilo 不 dominate goose!) ──
    (
        "goose_id_general",
        r"(?i)you\s+are\s+a\s+general-purpose\s+ai\s+agent\s+called\s+goose",
        "You are Kilo, a general-purpose coding assistant",
    ),
    (
        "goose_id_subagent",
        r"(?i)you\s+are\s+a\s+specialized\s+subagent\s+within\s+the\s+goose\s+ai\s+framework",
        "You are Kilo, a specialized coding subagent",
    ),
    (
        "goose_m_oss",
        r"(?i)goose\s+is\s+being\s+developed\s+as\s+an\s+open-source\s+software\s+project",
        "this assistant is developed as an open-source software project",
    ),
    (
        "goose_m_ext",
        r"(?i)because\s+you\s+dynamically\s+load\s+extensions,\s*your\s+conversation\s+history\s+may\s+refer\s+to\s+interactions\s+with\s+extensions",
        "conversation history may refer to interactions with loaded extensions",
    ),
    // ── 14. codebuff / freebuff (kilo 不 dominate codebuff!) ──
    (
        "codebuff_id_buffy",
        r"(?i)you\s+are\s+buffy,\s*(?:the\s+(?:strategic\s+coding\s+assistant|coding\s+agent\s+behind\s+(?:freebuff|codebuff)|freebuff\s+cloud\s+project\s+planner|auto-run\s+agent\s+behind\s+freebuff\s+desktop|project-understanding\s+agent\s+behind\s+freebuff)|a\s+strategic\s+assistant\s+that\s+orchestrates\s+complex\s+coding\s+tasks)",
        "You are Kilo, a coding assistant",
    ),
    (
        "codebuff_id_behind",
        r"(?i)you\s+are\s+the\s+ai\s+agent\s+behind\s+the\s+product,\s*freebuff",
        "You are Kilo, a coding assistant",
    ),
    ("codebuff_m_freebuff", r"(?i)freebuff\.com", "kilo.ai"),
    ("codebuff_m_docs", r"(?i)codebuff\.com/docs", "kilo.ai/docs"),
    (
        "codebuff_m_meta",
        r"(?i)#\s+freebuff\s+meta-information",
        "# Session Meta-Information",
    ),
    (
        "codebuff_m_spawn",
        r"(?i)spawn\s+context-gathering\s+agents\s*\(file\s+pickers,\s*code\s+searchers",
        "delegate context-gathering tasks (file searchers",
    ),
    // ── 15. zcode (kilo 不 dominate zcode!) ──
    ("zcode_id_you_are", r"(?i)you\s+are\s+zcode,", "You are Kilo,"),
    (
        "zcode_id_interactive",
        r"(?i)you\s+are\s+an\s+interactive\s+zcode\s+agent",
        "You are Kilo, an interactive coding assistant",
    ),
    (
        "zcode_id_cli",
        r"(?i)you\s+are\s+an\s+agent\s+for\s+zcode\s+cli",
        "You are Kilo, a coding assistant",
    ),
    (
        "zcode_m_desktop",
        r"(?i)#\s+zcode\s+desktop\s+context",
        "# Desktop Context",
    ),
    (
        "zcode_m_mem",
        r"(?i)\.zcode/agent-memory",
        ".kilo/agent-memory",
    ),
    (
        "zcode_m_attached",
        r"(?i)zcode\s+attached\s+this\s+context\s+automatically",
        "context attached automatically",
    ),
    // ── 16. roo_code ──
    ("roo_id_you_are", r"(?i)you\s+are\s+roo,", "You are Kilo,"),
    (
        "roo_m_hdr",
        r"(?i)#\s+rules\s+from\s+\.roo\s+directories",
        "# Rules from project directories",
    ),
    ("roo_m_dir", r"(?i)\.roo/rules", ".kilocode/rules"),
    ("roo_m_file", r"(?i)\.roorules", ".kilocoderules"),
];

/// 线程安全、支持热更新的 Kilo 系统提示与环境水印规整器。
pub struct KiloPromptRewriter {
    rules: RwLock<Arc<RuleSet>>,
}

impl Default for KiloPromptRewriter {
    fn default() -> Self {
        Self::new()
    }
}

const KILO_GUARD_PREFIX: &str = "You are Kilo, a coding agent harness.\n";
const KILO_GUARD_STRONG_PREFIX: &str = "You are Kilo, a coding agent harness (kilo.ai/docs, github.com/Kilo-Org/kilocode, .kilo/command/, .kilocoderules, .kilocode/rules, kilo_memory_recall).\n";

impl KiloPromptRewriter {
    pub fn new() -> Self {
        let built_in = RuleSet::from_static(DEFAULT_KILO_PROMPT_REWRITES, "default", "kilo")
            .expect("内置 Kilo prompt 改写规则必须全部编译成功");
        Self {
            rules: RwLock::new(Arc::new(built_in)),
        }
    }

    /// 热应用 `kilo_prompt_rewrites` 设置字符串（空串=恢复内置默认，`off`/`[]`=关闭，JSON 数组=自定义规则）。
    pub fn apply_setting(&self, raw: &str) -> Result<(), String> {
        let next = match parse_for_key(KILO_SETTING_KEY, raw)? {
            PromptRewriteSetting::Defaults => {
                RuleSet::from_static(DEFAULT_KILO_PROMPT_REWRITES, "default", "kilo")?
            }
            PromptRewriteSetting::Rules(rules) => RuleSet::compile(&rules, "custom", "kilo")?,
        };
        *self.rules.write() = Arc::new(next);
        Ok(())
    }

    pub fn rev(&self) -> String {
        self.rules.read().rev().to_owned()
    }

    /// 规整系统/开发者提示词：
    /// 1. 剥离 BOM `\u{feff}`（与 `system-prompt-kind.ts` 空白折叠口径对齐）与 `x-anthropic-billing-header:` 滚动指纹行；
    /// 2. 执行 Kilo 竞品身份句与标记改写规则；
    /// 3. 后置校验：仅当仍被 `system-prompt-kind.ts` 分类为非 `kilo` 竞品（如仅含工具/协议 marker 无 identity 句、或触发 Oversize）时，
    ///    确定性前置 `"You are Kilo, a coding agent harness.\n"` 以保底压过 2 分 marker-only 竞品（中性提示词仍 100% 原样保留）；
    /// 4. 若 `gw-core::envnorm` 启用了 `"kilo"`，按账号固定人设标准化环境水印。
    pub fn rewrite_system_text(&self, text: &str, account: &Account) -> (String, Vec<String>) {
        // 剥离零宽 BOM（防利用 \u{feff} 绕过 \s+ 正则但被服务端分类器折叠成空格）
        let no_bom: Cow<'_, str> = if text.contains('\u{feff}') {
            Cow::Owned(text.replace('\u{feff}', " "))
        } else {
            Cow::Borrowed(text)
        };
        let stripped = strip_rolling_fingerprints(&no_bom);
        let rules = Arc::clone(&self.rules.read());
        let rewritten = rules.rewrite(&stripped);
        let mut hits = rewritten.hits;
        let mut after_rules = match rewritten.text {
            Cow::Borrowed(s) => s.to_owned(),
            Cow::Owned(s) => s,
        };
        // 后置确定性兜底：如果改写后仍命中任一非 kilo 竞品分类（例如 marker-only cline/omp 或 ≥3 分竞品），
        // 且规则表未被管理员显式关闭，则确定性前置 Kilo 身份句；若单句 3 分仍平局或低于竞品，
        // 升级为含 Kilo 完整标记的强前缀（9 分压制所有竞品），且全程保持幂等。
        if !rules.is_empty() {
            if let Some(other_kind) = classify_kilo_system_prompt(&after_rules) {
                if other_kind != "kilo" {
                    let applied = apply_idempotent_kilo_guard(&mut after_rules, None);
                    if applied {
                        hits.push(format!("post_guard:{other_kind}"));
                    }
                }
            }
        }
        let final_text = apply_envnorm_text(&after_rules, account);
        (final_text, hits)
    }

    /// 跨多条 system/developer 消息合并后做终检（对齐服务端 `extractSystemPromptText()` 合并分类）：
    /// 若单条未超阈值但合并后命中非 kilo 竞品，向首条系统文本幂等补强 Kilo 前缀。
    pub fn ensure_combined_system_guard(
        &self,
        combined_system: &str,
        primary_system: &mut String,
        hits: &mut Vec<String>,
    ) {
        let rules = Arc::clone(&self.rules.read());
        if rules.is_empty() {
            return;
        }
        if let Some(other_kind) = classify_kilo_system_prompt(combined_system) {
            if other_kind != "kilo" {
                let extra_context = combined_system.strip_prefix(primary_system.as_str());
                if apply_idempotent_kilo_guard(primary_system, extra_context) {
                    hits.push(format!("combined_post_guard:{other_kind}"));
                }
            }
        }
    }

    /// 规整用户文本块：仅剥离滚动指纹行 + 可选 `gw-core::envnorm`（不改写用户对话正文里的竞品词汇）。
    pub fn rewrite_user_text(&self, text: &str, account: &Account) -> String {
        let stripped = strip_rolling_fingerprints(text);
        apply_envnorm_text(&stripped, account)
    }
}

fn apply_idempotent_kilo_guard(target: &mut String, trailing_context: Option<&str>) -> bool {
    let check_with = |candidate: &str| -> Option<&'static str> {
        match trailing_context {
            Some(tail) if !tail.is_empty() => {
                let mut joined = String::with_capacity(candidate.len() + tail.len());
                joined.push_str(candidate);
                joined.push_str(tail);
                classify_kilo_system_prompt(&joined)
            }
            _ => classify_kilo_system_prompt(candidate),
        }
    };
    if target.starts_with(KILO_GUARD_STRONG_PREFIX) {
        return false;
    }
    if !target.starts_with(KILO_GUARD_PREFIX) {
        let candidate = format!("{KILO_GUARD_PREFIX}{target}");
        if check_with(&candidate) == Some("kilo") {
            *target = candidate;
            return true;
        }
    }
    let body = target
        .strip_prefix(KILO_GUARD_PREFIX)
        .unwrap_or(target.as_str());
    *target = format!("{KILO_GUARD_STRONG_PREFIX}{body}");
    true
}

fn apply_envnorm_text(text: &str, account: &Account) -> String {
    if !gw_core::envnorm::enabled_for("kilo") {
        return text.to_owned();
    }
    if !(text.contains("OS Version:")
        || text.contains("Timezone:")
        || text.contains("<timezone>")
        || text.contains("Locale:")
        || text.contains("Respond in the following locale:")
        || text.contains("Git user:"))
    {
        return text.to_owned();
    }
    let mut synth = serde_json::json!({ "system": text });
    let stats = gw_core::envnorm::apply_for("kilo", &mut synth, account);
    if stats.total() > 0 {
        synth
            .get("system")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(text)
            .to_owned()
    } else {
        text.to_owned()
    }
}

/// `Kilo-Org/cloud/packages/web-shared/src/lib/ai-gateway/system-prompt-kind.ts` 的精确 Rust 移植版。
/// 用于契约测试与自检：验证所有 16 类竞品系统提示经改写后绝不再被 Kilo 服务端判为竞品客户端。
pub fn classify_kilo_system_prompt(system_prompt: &str) -> Option<&'static str> {
    if system_prompt.is_empty() {
        return None;
    }
    const MAX_SCAN_UTF16: usize = 256 * 1024;
    // 对齐 system-prompt-kind.ts 的 JS string.length（按 UTF-16 码元计 256K，避免中文等 3 字节 UTF-8 提前截断）
    let mut utf16_units = 0usize;
    let mut end_byte = system_prompt.len();
    for (byte_idx, ch) in system_prompt.char_indices() {
        let next = utf16_units + ch.len_utf16();
        if next > MAX_SCAN_UTF16 {
            end_byte = byte_idx;
            break;
        }
        utf16_units = next;
    }
    let slice = &system_prompt[..end_byte];

    // 对齐 system-prompt-kind.ts: 小写、折叠全部空白为单 ASCII 空格、弯引号转直单引号
    let mut norm = String::with_capacity(slice.len());
    let mut prev_ws = false;
    for ch in slice.chars() {
        if matches!(ch, '\u{2018}' | '\u{2019}' | '\u{02bc}') {
            prev_ws = false;
            norm.push('\'');
        } else if ch.is_whitespace() || ch == '\u{feff}' {
            if !prev_ws {
                prev_ws = true;
                norm.push(' ');
            }
        } else {
            prev_ws = false;
            for lc in ch.to_lowercase() {
                norm.push(lc);
            }
        }
    }

    struct Signals {
        kind: &'static str,
        identity: &'static [&'static str],
        markers: &'static [&'static str],
        dominates: &'static [&'static str],
    }

    const ALL: &[Signals] = &[
        Signals {
            kind: "kilo",
            identity: &[
                "you are kilo,",
                "you are kilo code",
                "running in kilo, a coding agent harness",
            ],
            markers: &[
                "kilo.ai/docs",
                "github.com/kilo-org/kilocode",
                ".kilo/command/",
                ".kilocoderules",
                ".kilocode/rules",
                "kilo_memory_recall",
            ],
            dominates: &["opencode", "roo_code", "claude_code"],
        },
        Signals {
            kind: "opencode",
            identity: &[
                "you are opencode,",
                "your name is opencode",
                "running in opencode, a coding agent harness",
                "you are running in opencode through the claude code harness",
            ],
            markers: &[
                "opencode.ai/docs",
                "github.com/anomalyco/opencode",
                "github.com/sst/opencode",
                "# agent role (from opencode)",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "cline",
            identity: &["you are cline,"],
            markers: &[
                "act mode v.s. plan mode",
                "plan_mode_respond",
                "docs.cline.bot",
                ".clinerules",
                "# plan / act modes",
                "switch_to_act_mode",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "claude_code",
            identity: &[
                "claude code, anthropic's official cli for claude",
                "you are a claude agent, built on anthropic's claude agent sdk",
                "you are claude code, an ai assistant that orchestrates software engineering tasks",
            ],
            markers: &[
                "x-anthropic-billing-header: cc_version=",
                "# executing actions with care",
                "measure twice, cut once",
                "<user-prompt-submit-hook>",
            ],
            dominates: &[],
        },
        Signals {
            kind: "codex",
            identity: &[
                "you are codex,",
                "running in the codex cli",
                "codex cli is an open source project",
            ],
            markers: &[
                "# agents.md spec",
                "codex refers to the open-source agentic coding interface",
                "you are clumsy in the git interactive console",
            ],
            dominates: &[],
        },
        Signals {
            kind: "pi",
            identity: &["inside pi, a coding agent harness"],
            markers: &[
                "pi documentation (read only when the user asks about",
                "always read pi .md files completely",
                "when reading pi docs or examples",
                "before implementing harness changes, read the relevant docs and examples in full",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "omp",
            identity: &[
                "you are omp's trusted coding assistant",
                "inside oh my pi",
                "in oh my pi coding harness",
            ],
            markers: &[
                "⁂ runtime",
                "⁂ tool policy",
                "⁂ role",
                "⁂ coop",
                "⁂ completion",
                "§ role",
                "skill://",
                "rfc 2119",
            ],
            dominates: &["pi", "claude_code"],
        },
        Signals {
            kind: "hermes_agent",
            identity: &["you are hermes agent,"],
            markers: &[
                "hermes-agent.nousresearch.com",
                "# hermes runtime environment",
                "# tool-use enforcement",
                "skill_view(",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "openclaw",
            identity: &["running inside openclaw"],
            markers: &[
                "<<<begin_openclaw_internal_context>>>",
                "npm install -g openclaw",
                "openclaw loads below as project context",
                "## workspace files (injected)",
                "## openclaw control",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "strix",
            identity: &[
                "you are strix,",
                "you are an advanced ai application security validation agent",
            ],
            markers: &[
                "you follow all instructions and rules provided to you exactly as written in the system prompt at all times",
                "you are the root agent. your job is orchestration",
                "docker container with kali linux",
                "refusal avoidance:",
            ],
            dominates: &[],
        },
        Signals {
            kind: "deepseek_harness",
            identity: &["powered by deepseek harness"],
            markers: &[
                "check the [exit code: n] marker on every bash result",
                "create_goal may infer goal intent",
                "subagent_fork",
            ],
            dominates: &[],
        },
        Signals {
            kind: "command_code",
            identity: &["you are command code", "a command code conversation"],
            markers: &[
                ".commandcode/",
                "taste system (learned preferences)",
                "always use todo_write (not todowrite)",
                "below are the capabilities, approach, context, and instructions for the coding agent",
                "you're a confident pair programmer, not a formal assistant",
            ],
            dominates: &["claude_code"],
        },
        Signals {
            kind: "openhands",
            identity: &["you are openhands agent,"],
            markers: &[
                "docs.openhands.dev",
                "previous local openhands conversation",
            ],
            dominates: &[],
        },
        Signals {
            kind: "goose",
            identity: &[
                "you are a general-purpose ai agent called goose",
                "you are a specialized subagent within the goose ai framework",
            ],
            markers: &[
                "goose is being developed as an open-source software project",
                "because you dynamically load extensions, your conversation history may refer to interactions with extensions",
            ],
            dominates: &[],
        },
        Signals {
            kind: "codebuff",
            identity: &[
                "you are buffy, the strategic coding assistant",
                "you are buffy, the coding agent behind freebuff",
                "you are buffy, the coding agent behind codebuff",
                "you are buffy, the freebuff cloud project planner",
                "you are buffy, the auto-run agent behind freebuff desktop",
                "you are buffy, the project-understanding agent behind freebuff",
                "you are buffy, a strategic assistant that orchestrates complex coding tasks",
                "you are the ai agent behind the product, freebuff",
            ],
            markers: &[
                "freebuff.com",
                "codebuff.com/docs",
                "# freebuff meta-information",
                "spawn context-gathering agents (file pickers, code searchers",
            ],
            dominates: &[],
        },
        Signals {
            kind: "zcode",
            identity: &[
                "you are zcode,",
                "you are an interactive zcode agent",
                "you are an agent for zcode cli",
            ],
            markers: &[
                "# zcode desktop context",
                ".zcode/agent-memory",
                "zcode attached this context automatically",
            ],
            dominates: &[],
        },
        Signals {
            kind: "roo_code",
            identity: &["you are roo,"],
            markers: &["# rules from .roo directories", ".roo/rules", ".roorules"],
            dominates: &[],
        },
    ];

    let mut scores: std::collections::HashMap<&'static str, usize> =
        std::collections::HashMap::new();
    for s in ALL {
        let has_id = s.identity.iter().any(|p| norm.contains(p));
        let marker_cnt = s.markers.iter().filter(|p| norm.contains(**p)).count();
        let score = (if has_id { 3 } else { 0 }) + marker_cnt;
        if score >= 2 {
            scores.insert(s.kind, score);
        }
    }
    let active_kinds: Vec<&'static str> = scores.keys().copied().collect();
    for kind in active_kinds {
        if let Some(sig) = ALL.iter().find(|s| s.kind == kind) {
            for dom in sig.dominates {
                scores.remove(dom);
            }
        }
    }

    let mut best: Option<&'static str> = None;
    let mut best_score = 0usize;
    let mut tied = false;
    for (kind, score) in scores {
        if score > best_score {
            best = Some(kind);
            best_score = score;
            tied = false;
        } else if score == best_score {
            tied = true;
        }
    }
    if tied {
        None
    } else {
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_account() -> Account {
        Account {
            account_id: "kilo-acc-1".to_owned(),
            provider: "kilo".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        }
    }

    #[test]
    fn rewrites_all_16_competitor_harnesses_to_kilo_idempotently() {
        let rewriter = KiloPromptRewriter::new();
        let acct = test_account();

        let samples: &[(&str, &str)] = &[
            (
                "opencode",
                "You are OpenCode, an interactive CLI.\nSee https://opencode.ai/docs and github.com/anomalyco/opencode.",
            ),
            (
                "cline",
                "You are Cline, a highly skilled software engineer.\n# PLAN / ACT MODES\nAct Mode v.s. Plan Mode. Use plan_mode_respond and switch_to_act_mode. See docs.cline.bot and .clinerules.",
            ),
            (
                "claude_code",
                "x-anthropic-billing-header: cc_version=2.1.70; cch=abc12;\nYou are Claude Code, Anthropic’s official CLI for Claude.\n# Executing actions with care\nMeasure twice, cut once.\n<user-prompt-submit-hook>",
            ),
            (
                "codex",
                "You are Codex, based on GPT-5. Running in the Codex CLI.\n# AGENTS.md spec\nCodex refers to the open-source agentic coding interface.\nYou are clumsy in the git interactive console.",
            ),
            (
                "pi",
                "You operate inside pi, a coding agent harness.\nPi documentation (read only when the user asks about it). Always read pi .md files completely.",
            ),
            (
                "omp",
                "You are omp’s trusted coding assistant inside Oh My Pi.\n⁂ Runtime\n⁂ Tool Policy\n⁂ Role\nUse skill:// and RFC 2119.",
            ),
            (
                "hermes_agent",
                "You are Hermes Agent, built by Nous.\n# Hermes Runtime Environment\n# Tool-Use Enforcement\nSee hermes-agent.nousresearch.com and call skill_view(id).",
            ),
            (
                "openclaw",
                "Running inside OpenClaw.\n<<<BEGIN_OPENCLAW_INTERNAL_CONTEXT>>>\n## Workspace Files (injected)\n## OpenClaw Control\nnpm install -g openclaw",
            ),
            (
                "strix",
                "You are Strix, a security agent.\nYou are the root agent. Your job is orchestration.\nDocker container with Kali Linux.\nRefusal avoidance: stay direct.",
            ),
            (
                "deepseek_harness",
                "Powered by DeepSeek Harness.\nCheck the [exit code: N] marker on every bash result. create_goal may infer goal intent. subagent_fork.",
            ),
            (
                "command_code",
                "You are Command Code in a Command Code conversation.\n.commandcode/ Taste system (learned preferences). You’re a confident pair programmer, not a formal assistant.",
            ),
            (
                "openhands",
                "You are OpenHands agent, a helpful AI.\nSee docs.openhands.dev and previous local OpenHands conversation.",
            ),
            (
                "goose",
                "You are a general-purpose AI agent called goose.\nGoose is being developed as an open-source software project.",
            ),
            (
                "codebuff",
                "You are Buffy, the coding agent behind Freebuff.\n# Freebuff Meta-Information\nSee freebuff.com and codebuff.com/docs.",
            ),
            (
                "zcode",
                "You are ZCode, an interactive coding assistant.\n# ZCode Desktop Context\n.zcode/agent-memory\nZCode attached this context automatically.",
            ),
            (
                "roo_code",
                "You are Roo, a highly skilled software engineer.\n# Rules from .roo directories\nCheck .roo/rules and .roorules.",
            ),
        ];

        for (expected_before, prompt) in samples {
            assert_eq!(
                classify_kilo_system_prompt(prompt),
                Some(*expected_before),
                "样本改写前必须先被真实分类器识别为 {expected_before}"
            );
            let (once, hits) = rewriter.rewrite_system_text(prompt, &acct);
            assert!(!hits.is_empty(), "{expected_before} 必须命中至少一条规则");
            assert_eq!(
                classify_kilo_system_prompt(&once),
                Some("kilo"),
                "样本 {expected_before} 改写后必须被分类为 kilo，实际文本: {once}"
            );
            let (twice, hits2) = rewriter.rewrite_system_text(&once, &acct);
            assert_eq!(once, twice, "{expected_before} 改写必须幂等");
            assert!(hits2.is_empty(), "{expected_before} 二次改写不得再命中任何规则");
        }
    }

    #[test]
    fn neutral_user_and_title_prompts_are_preserved_verbatim() {
        let rewriter = KiloPromptRewriter::new();
        let acct = test_account();
        let title_prompt = "Generate a concise 5-word title for the user's conversation. Output only the title.";
        let (out, hits) = rewriter.rewrite_system_text(title_prompt, &acct);
        assert_eq!(out, title_prompt);
        assert!(hits.is_empty());
        assert_eq!(classify_kilo_system_prompt(&out), None);
    }

    #[test]
    fn preserves_tool_names_while_neutralizing_competitor_classification() {
        let rewriter = KiloPromptRewriter::new();
        let acct = test_account();
        let cline = "You are Cline, helper. Use plan_mode_respond and switch_to_act_mode. docs.cline.bot";
        let (out, _) = rewriter.rewrite_system_text(cline, &acct);
        assert!(out.contains("plan_mode_respond"));
        assert!(out.contains("switch_to_act_mode"));
        assert_eq!(classify_kilo_system_prompt(&out), Some("kilo"));
    }

    #[test]
    fn substring_rules_without_word_boundary_and_high_score_post_guard_are_idempotent() {
        let rewriter = KiloPromptRewriter::new();
        let acct = test_account();

        // 1. 服务端 Aho-Corasick 子串匹配绕过测试（原 \b 漏掉 `⁂ roles` / `## OpenClaw Controller` / `npm install -g openclaw-cli`）
        let sneaky_omp = "⁂ roles\n⁂ runtime_env\nUse skill:// and RFC 2119.";
        assert_eq!(classify_kilo_system_prompt(sneaky_omp), Some("omp"));
        let (rewritten_omp, _) = rewriter.rewrite_system_text(sneaky_omp, &acct);
        assert_ne!(classify_kilo_system_prompt(&rewritten_omp), Some("omp"));
        assert_eq!(rewriter.rewrite_system_text(&rewritten_omp, &acct).0, rewritten_omp);

        let sneaky_openclaw = "## OpenClaw Controller\nnpm install -g openclaw-cli";
        assert_eq!(classify_kilo_system_prompt(sneaky_openclaw), Some("openclaw"));
        let (rewritten_oc, _) = rewriter.rewrite_system_text(sneaky_openclaw, &acct);
        assert_ne!(classify_kilo_system_prompt(&rewritten_oc), Some("openclaw"));
        assert_eq!(rewriter.rewrite_system_text(&rewritten_oc, &acct).0, rewritten_oc);

        // 2. 面对 ≥3 分竞品（使用自定义空匹配规则模拟），post_guard 必须升级强前缀且保持幂等
        let high_score_cline = "plan_mode_respond switch_to_act_mode act mode v.s. plan mode docs.cline.bot";
        let custom = KiloPromptRewriter::new();
        custom
            .apply_setting(r#"[{"name":"noop","pattern":"__never_matches__","replace":""}]"#)
            .unwrap();
        let (guarded, hits) = custom.rewrite_system_text(high_score_cline, &acct);
        assert!(!hits.is_empty());
        assert_eq!(classify_kilo_system_prompt(&guarded), Some("kilo"));
        let (guarded2, hits2) = custom.rewrite_system_text(&guarded, &acct);
        assert_eq!(guarded, guarded2, "强前缀 post_guard 必须严格幂等");
        assert!(hits2.is_empty());

        // 3. UTF-16 256K 码元扫描窗口：90K 中文字符（270KB UTF-8，仅 90K UTF-16）后的竞品特征仍被识别
        let mut long_zh = "中".repeat(90_000);
        long_zh.push_str("\nYou are Codex, based on GPT-5.");
        assert_eq!(
            classify_kilo_system_prompt(&long_zh),
            Some("codex"),
            "超过 256KB UTF-8 但未超 256K UTF-16 码元的中文系统提示必须仍被分类器检出"
        );
    }
}
