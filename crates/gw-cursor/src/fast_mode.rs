//! 默认开 Cursor 的 fast 模式(Anthropic fast mode,Cursor 目录原话「同一个模型,2 倍价格」)。
//!
//! ## 为什么
//! 用户 2026-11-10 要求:能开 fast 的型号默认都开,接受上游 2 倍成本。客户端自己的 fast 请求
//! 此前从不透传(网关不读 `speed`,最近 1500 条请求体里也没有一条带它)。
//!
//! ## 哪些型号
//! 线协议上 fast 是模型参数 `fast=true`(实时目录对应 `<名>-<档>-fast` 变体)。2026-11-10
//! 逐个实测(各 1 条最小请求):opus-5.5(账单计费型号 `claude-opus-5-5-high-fast`)、opus-5、
//! opus-4.8 通过;opus-4.7 回 `ERROR_PROVIDER_ERROR`;fable-5.2 带 fast 3/3 回
//! `ERROR_RESOURCE_EXHAUSTED`(不带 fast 正常);sonnet/haiku-5.5 目录里没有 fast 变体。
//! 用户确认只开 opus 系 —— 默认清单 [`DEFAULT_FAST_MODELS`]。
//!
//! ## 改清单
//! 清单写在代码里,改了要重新部署 worker-cursor。没做成热设置:worker 的热设置走 gw-core 里
//! 有类型的 `SystemSettings`,加键要连带改 gw-core 和 router。不在清单里的型号一律不动
//! (参数写错上游会拒掉整个请求)。
//!
//! ## 代价
//! fast 与普通模式的上游缓存不通用:切到 fast 后每个会话第一轮整段重写缓存(按 2 倍价)。

use crate::run::Model;

/// 实测通过、用户确认默认开 fast 的型号。
pub const DEFAULT_FAST_MODELS: &[&str] = &["claude-opus-5-5", "claude-opus-5", "claude-opus-4-8"];

/// 型号在清单里就把 `fast` 参数设成 `true`(没有这个键就补上);不在清单里不动。
pub fn apply_fast_pref(model: &mut Model) -> bool {
    let list: Vec<String> = DEFAULT_FAST_MODELS.iter().map(|s| (*s).to_string()).collect();
    apply_fast_pref_with(model, &list)
}

/// [`apply_fast_pref`] 的纯函数版(清单由调用方给,测试不碰进程全局)。
pub fn apply_fast_pref_with(model: &mut Model, list: &[String]) -> bool {
    if !list.iter().any(|m| m.eq_ignore_ascii_case(&model.name)) {
        return false;
    }
    match model.params.iter_mut().find(|(k, _)| k == "fast") {
        Some((_, v)) => *v = "true".to_string(),
        None => model.params.push(("fast".to_string(), "true".to_string())),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Vec<String> {
        DEFAULT_FAST_MODELS.iter().map(|s| (*s).to_string()).collect()
    }

    fn fast_of(m: &Model) -> Option<&str> {
        m.params.iter().find(|(k, _)| k == "fast").map(|(_, v)| v.as_str())
    }

    #[test]
    fn 默认清单里的_opus_开_fast_没有键就补上() {
        let mut m = Model::with_params("claude-opus-5-5", &[("context", "300k"), ("effort", "high")]);
        assert!(apply_fast_pref_with(&mut m, &defaults()));
        assert_eq!(fast_of(&m), Some("true"));
        // 其它参数不动、顺序不变,fast 追加在最后(与目录里带 fast 的型号同一写法)。
        assert_eq!(m.params[0], ("context".into(), "300k".into()));
        assert_eq!(m.params[1], ("effort".into(), "high".into()));
    }

    #[test]
    fn 目录里本来是_fast_false_的改成_true_不重复加键() {
        let mut m = Model::with_params(
            "claude-opus-4-8",
            &[("thinking", "true"), ("context", "300k"), ("effort", "high"), ("fast", "false")],
        );
        assert!(apply_fast_pref_with(&mut m, &defaults()));
        assert_eq!(fast_of(&m), Some("true"));
        assert_eq!(m.params.iter().filter(|(k, _)| k == "fast").count(), 1);
    }

    #[test]
    fn 实测开不了或没有_fast_变体的型号不动() {
        for name in ["claude-fable-5-2", "claude-opus-4-7", "claude-sonnet-5-5", "claude-haiku-5-5", "gpt-5.5"] {
            let mut m = Model::with_params(name, &[("fast", "false")]);
            assert!(!apply_fast_pref_with(&mut m, &defaults()), "{name}");
            assert_eq!(fast_of(&m), Some("false"), "{name}");
        }
        let mut bare = Model::with_params("claude-fable-5-2", &[]);
        apply_fast_pref_with(&mut bare, &defaults());
        assert!(bare.params.is_empty(), "fable-5.2 带 fast 上游回 RESOURCE_EXHAUSTED,绝不能补键");
    }

    #[test]
    fn 清单为空就全关() {
        let mut m = Model::with_params("claude-opus-5-5", &[("effort", "high")]);
        assert!(!apply_fast_pref_with(&mut m, &[]));
        assert_eq!(fast_of(&m), None);
    }
}
