//! agy 渠道「客户端系统提示改写」规则的配置格式与校验(热设置 `agy_prompt_rewrites`)。
//!
//! 背景(2026-11-22 实测):Codex 桌面版的系统提示首句 `You are Codex, a coding agent based on GPT-5.`
//! 经 agy 渠道发给 `gemini-4-carbon` 时,上游一律回 429 `RESOURCE_EXHAUSTED`(额度充足);只把这一句
//! 换成 `You are a coding agent.`、其余原样即成功。所以网关要把客户端的产品身份声明做固定替换。
//!
//! 这里只管**格式与合法性**(admin 写侧与 worker 读侧共用),规则的执行在 `gw-agy::prompt_rewrite`。
//!
//! 设置值是字符串(与 `agy_tool_guard` 同一套语义,方便热改与回滚):
//! - 空串 = 使用 gw-agy 内置默认规则;
//! - `off` 或 `[]` = 全部关闭;
//! - 其余 = JSON 数组,元素 `{"name","pattern","replace","enabled"}`。`replace` 是**字面量**,
//!   不做 `$1` 分组展开,保证同一输入永远得到同一输出。

use serde::{Deserialize, Serialize};

pub const SETTING_KEY: &str = "agy_prompt_rewrites";
pub const KILO_SETTING_KEY: &str = "kilo_prompt_rewrites";

const MAX_RULES: usize = 64;
const MAX_NAME_LEN: usize = 64;
const MAX_PATTERN_LEN: usize = 1000;
const MAX_REPLACE_LEN: usize = 1000;
/// 单条正则编译后的大小上限,防止病态模式拖慢每个请求。
const REGEX_SIZE_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptRewriteRule {
    pub name: String,
    pub pattern: String,
    #[serde(default)]
    pub replace: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// 设置值的三种形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptRewriteSetting {
    /// 空串:用内置默认规则。
    Defaults,
    /// 显式规则表(可以为空 = 全部关闭)。
    Rules(Vec<PromptRewriteRule>),
}

/// 解析并校验设置字符串。
pub fn parse(raw: &str) -> Result<PromptRewriteSetting, String> {
    parse_for_key(SETTING_KEY, raw)
}

/// 按指定设置键名解析并校验规则字符串（`agy_prompt_rewrites` 与 `kilo_prompt_rewrites` 共用）。
pub fn parse_for_key(setting_key: &str, raw: &str) -> Result<PromptRewriteSetting, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(PromptRewriteSetting::Defaults);
    }
    if s.eq_ignore_ascii_case("off") {
        return Ok(PromptRewriteSetting::Rules(Vec::new()));
    }
    let rules: Vec<PromptRewriteRule> = serde_json::from_str(s)
        .map_err(|e| format!("{setting_key} 须为空串、off 或规则 JSON 数组: {e}"))?;
    validate_rules_for(setting_key, &rules)?;
    Ok(PromptRewriteSetting::Rules(rules))
}

/// 编译一条规则的正则(gw-agy / gw-kilo 执行侧也用它,保证两边编译选项一致)。
pub fn compile_pattern(pattern: &str) -> Result<regex::Regex, String> {
    regex::RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("正则编译失败: {e}"))
}

fn validate_rules_for(setting_key: &str, rules: &[PromptRewriteRule]) -> Result<(), String> {
    if rules.len() > MAX_RULES {
        return Err(format!("{setting_key} 最多 {MAX_RULES} 条,收到 {}", rules.len()));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, r) in rules.iter().enumerate() {
        validate_rule_for(setting_key, i, r)?;
        if !seen.insert(r.name.trim()) {
            return Err(format!("{setting_key} 第 {i} 条规则名 `{}` 重复", r.name.trim()));
        }
    }
    Ok(())
}

fn validate_rule_for(setting_key: &str, i: usize, r: &PromptRewriteRule) -> Result<(), String> {
    let at = |msg: String| format!("{setting_key} 第 {i} 条: {msg}");
    let name = r.name.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(at(format!("name 须为 1..={MAX_NAME_LEN} 字节")));
    }
    if r.pattern.is_empty() || r.pattern.len() > MAX_PATTERN_LEN {
        return Err(at(format!("pattern 须为 1..={MAX_PATTERN_LEN} 字节")));
    }
    if r.replace.len() > MAX_REPLACE_LEN {
        return Err(at(format!("replace 最长 {MAX_REPLACE_LEN} 字节")));
    }
    let re = compile_pattern(&r.pattern).map_err(at)?;
    if re.is_match("") {
        return Err(at("pattern 不能匹配空串(会在每个位置插入替换文本)".into()));
    }
    Ok(())
}

/// admin `PUT /settings` 写侧校验:接受字符串或 JSON 数组,归一化成存储用的字符串。
/// 不是本模块的键返回 `None`。
pub fn validate_setting(key: &str, v: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
    if key != SETTING_KEY && key != KILO_SETTING_KEY {
        return None;
    }
    let raw = match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(_) => v.to_string(),
        serde_json::Value::Null => String::new(),
        _ => return Some(Err(format!("{key} 须为字符串或规则数组"))),
    };
    Some(parse_for_key(key, &raw).map(|parsed| serde_json::Value::String(canonical(&raw, &parsed))))
}

/// 存储形态:空串 / `off` / 紧凑 JSON(字段顺序固定,同一规则表永远存成同一个字符串)。
fn canonical(raw: &str, parsed: &PromptRewriteSetting) -> String {
    match parsed {
        PromptRewriteSetting::Defaults => String::new(),
        PromptRewriteSetting::Rules(r) if r.is_empty() && raw.trim().eq_ignore_ascii_case("off") => "off".into(),
        PromptRewriteSetting::Rules(r) => serde_json::to_string(r).unwrap_or_else(|_| raw.trim().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(name: &str, pattern: &str, replace: &str) -> serde_json::Value {
        json!({"name": name, "pattern": pattern, "replace": replace})
    }

    #[test]
    fn empty_means_defaults_and_off_means_disabled() {
        assert_eq!(parse("").unwrap(), PromptRewriteSetting::Defaults);
        assert_eq!(parse("  ").unwrap(), PromptRewriteSetting::Defaults);
        assert_eq!(parse("OFF").unwrap(), PromptRewriteSetting::Rules(vec![]));
        assert_eq!(parse("[]").unwrap(), PromptRewriteSetting::Rules(vec![]));
    }

    #[test]
    fn parses_rules_with_enabled_default_true() {
        let raw = json!([rule("a", "You are X\\.", "You are a coding agent.")]).to_string();
        let PromptRewriteSetting::Rules(r) = parse(&raw).unwrap() else { panic!("应为规则表") };
        assert_eq!(r.len(), 1);
        assert!(r[0].enabled);
        assert_eq!(r[0].replace, "You are a coding agent.");
    }

    #[test]
    fn rejects_bad_rules() {
        let bad_re = json!([rule("a", "(unclosed", "")]).to_string();
        assert!(parse(&bad_re).unwrap_err().contains("正则"));
        let empty_match = json!([rule("a", "x*", "y")]).to_string();
        assert!(parse(&empty_match).unwrap_err().contains("空串"));
        let dup = json!([rule("a", "x", ""), rule(" a ", "y", "")]).to_string();
        assert!(parse(&dup).unwrap_err().contains("重复"));
        let noname = json!([rule("", "x", "")]).to_string();
        assert!(parse(&noname).unwrap_err().contains("name"));
        let too_many: Vec<_> = (0..=MAX_RULES).map(|i| rule(&format!("r{i}"), "x", "")).collect();
        assert!(parse(&json!(too_many).to_string()).unwrap_err().contains("最多"));
        assert!(parse("{\"name\":\"a\"}").is_err(), "对象不是数组");
    }

    #[test]
    fn validate_setting_normalizes_both_shapes() {
        let arr = json!([{"pattern": "x", "name": "a", "replace": "y"}]);
        let from_arr = validate_setting(SETTING_KEY, &arr).unwrap().unwrap();
        let from_str = validate_setting(SETTING_KEY, &json!(arr.to_string())).unwrap().unwrap();
        assert_eq!(from_arr, from_str, "数组与字符串两种写法存成同一个值");
        assert_eq!(
            from_arr,
            json!(r#"[{"name":"a","pattern":"x","replace":"y","enabled":true}]"#),
            "字段顺序固定"
        );
        assert_eq!(validate_setting(SETTING_KEY, &json!(" Off ")).unwrap().unwrap(), json!("off"));
        assert_eq!(validate_setting(SETTING_KEY, &json!("")).unwrap().unwrap(), json!(""));
        assert_eq!(validate_setting(SETTING_KEY, &json!(null)).unwrap().unwrap(), json!(""));
        assert!(validate_setting(SETTING_KEY, &json!(3)).unwrap().is_err());
        assert!(validate_setting(SETTING_KEY, &json!("[{\"name\":\"a\",\"pattern\":\"(\"}]")).unwrap().is_err());
        assert!(validate_setting("agy_tool_guard", &json!("x")).is_none(), "不是本模块的键");

        let kilo_ok = validate_setting(KILO_SETTING_KEY, &arr).unwrap().unwrap();
        assert_eq!(kilo_ok, from_arr);
        assert_eq!(validate_setting(KILO_SETTING_KEY, &json!("off")).unwrap().unwrap(), json!("off"));
        let kilo_err = validate_setting(KILO_SETTING_KEY, &json!(123)).unwrap().unwrap_err();
        assert!(kilo_err.contains(KILO_SETTING_KEY), "报错应带准确键名: {kilo_err}");
    }
}
