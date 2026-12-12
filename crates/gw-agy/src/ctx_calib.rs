//! 上下文上限的「真实 token」校准(2026-11-19)。
//!
//! 网关拦超长请求原本只看本地估算([`gw_core::text_tokens`],西文按 4 字符 1 token)。
//! 但谷歌的分词器对代码/JSON 切得更碎,再加上 agy 自己的系统提示和工具声明,
//! 11-19 线上实测「谷歌实际 input / 本地估算」:hydrogen 中位 1.46(p90 1.74)、
//! carbon 1.38(p90 1.55)、argon 约 1.8。所以估算 450k 时实际常常已到 600k+,
//! 24 小时内有 89 个请求超过 512k 还被放行,而真 agy 在 512k 之前就会自己压缩,
//! 不会把这么长的上下文发给谷歌。
//!
//! 做法:每轮完成后记下「本地估算 → 谷歌实际」的比例;
//! - 同一段对话下一轮直接用它上一轮的比例(同一段内容的分词口径最稳定);
//! - 新对话 / 重建没有历史时,用该模型族最近的滑动平均(初值取线上中位数)。
//!   不取 p90:11-19 回放里 p90 会把一批实际只有 20 万~40 万的请求误拦;取中位数时
//!   没历史的首轮偶尔漏一个超线的,下一轮就有该对话自己的比例兜住。
//!
//! 预测出的「谷歌实际 token」再和真实上限比([`crate::models::upstream_context_limit_for`])。
//! 状态只在内存里,worker 重启后从初值重新学;不影响计费,只影响拦截。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 对话级比例保留多久(长对话中间隔几小时再继续也能用上)。
const CONV_TTL: Duration = Duration::from_secs(6 * 3600);
/// 对话级记录上限,超了先清过期的,再不够就整表清空(只是退回模型级比例,不影响正确性)。
const MAX_CONVS: usize = 20_000;
/// 估算太小时比例噪声大(固定开销占比高),不拿来学习。
const MIN_ESTIMATE_TO_LEARN: u64 = 20_000;
/// 比例的合理区间:低于 1 说明估算偏高(不会少拦),高于 2.5 多半是一轮里有多次内部生成被累加。
const RATIO_MIN: f64 = 1.0;
const RATIO_MAX: f64 = 2.5;
/// 模型级滑动平均的更新权重。
const EWMA_ALPHA: f64 = 0.1;

/// 一次预测的结果(日志/文案用)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prediction {
    /// 预测的谷歌实际 input token。
    pub predicted: u64,
    /// 用到的比例。
    pub ratio: f64,
    /// 比例来自同一对话(true)还是模型级平均(false)。
    pub from_conv: bool,
}

struct State {
    conv: HashMap<String, (f64, Instant)>,
    model: HashMap<&'static str, f64>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            conv: HashMap::new(),
            model: HashMap::new(),
        })
    })
}

/// 模型族:同族分词口径一致,共用一个平均比例。
fn family(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m.contains("argon") {
        "argon"
    } else if m.contains("carbon") || m.contains("orchestrator") {
        "carbon"
    } else if m.contains("hydrogen") {
        "hydrogen"
    } else if m.starts_with("claude-") {
        // Claude 分词口径与 Gemini 不同,单列一族免得和 neon 等共用平均比例(初值同 other)
        "claude"
    } else {
        "other"
    }
}

/// 没有任何观测时的初值:取 11-19 线上中位数(hydrogen 1.46、carbon 1.38、argon 约 1.8)。
fn default_ratio(family: &str) -> f64 {
    match family {
        "argon" => 1.8,
        "carbon" => 1.38,
        "hydrogen" => 1.46,
        _ => 1.4,
    }
}

fn clamp_ratio(r: f64) -> f64 {
    r.clamp(RATIO_MIN, RATIO_MAX)
}

/// 记录一轮的「本地估算 → 谷歌实际」(只在估算够大、两者都有效时学习)。
pub fn observe(conv: &str, model: &str, estimated: u64, actual: u64) {
    if estimated < MIN_ESTIMATE_TO_LEARN || actual == 0 {
        return;
    }
    let ratio = clamp_ratio(actual as f64 / estimated as f64);
    let fam = family(model);
    let Ok(mut st) = state().lock() else {
        return;
    };
    if st.conv.len() >= MAX_CONVS {
        let now = Instant::now();
        st.conv.retain(|_, (_, at)| now.duration_since(*at) < CONV_TTL);
        if st.conv.len() >= MAX_CONVS {
            st.conv.clear();
        }
    }
    if !conv.is_empty() {
        st.conv.insert(conv.to_string(), (ratio, Instant::now()));
    }
    let prev = st.model.get(fam).copied().unwrap_or_else(|| default_ratio(fam));
    st.model.insert(fam, clamp_ratio(prev + EWMA_ALPHA * (ratio - prev)));
}

/// 按本地估算预测谷歌实际 input token。
pub fn predict(conv: &str, model: &str, estimated: u64) -> Prediction {
    let fam = family(model);
    let (ratio, from_conv) = match state().lock() {
        Ok(st) => match st.conv.get(conv) {
            Some((r, at)) if !conv.is_empty() && at.elapsed() < CONV_TTL => (*r, true),
            _ => (
                st.model.get(fam).copied().unwrap_or_else(|| default_ratio(fam)),
                false,
            ),
        },
        Err(_) => (default_ratio(fam), false),
    };
    Prediction {
        predicted: (estimated as f64 * ratio).round() as u64,
        ratio,
        from_conv,
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    if let Ok(mut st) = state().lock() {
        st.conv.clear();
        st.model.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 全局状态:本模块测试串行跑(共用一把锁),避免互相污染。
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn 没有观测时按模型族初值预测() {
        let _g = SERIAL.lock().unwrap();
        reset_for_test();
        let p = predict("c-none", "gemini-4-hydrogen-high", 300_000);
        assert!(!p.from_conv);
        assert_eq!(p.ratio, 1.46);
        assert_eq!(p.predicted, 438_000);
        assert_eq!(predict("c-none", "gemini-4-argon", 100_000).ratio, 1.8);
    }

    #[test]
    fn claude_单列一族_不与_neon_共用族平均() {
        let _g = SERIAL.lock().unwrap();
        reset_for_test();
        assert_eq!(family("claude-opus-5-5-high"), "claude");
        assert_eq!(family("gemini-4-neon-high"), "other");
        observe("c-neon", "gemini-4-neon-high", 200_000, 400_000);
        let p = predict("c-claude-new", "claude-opus-5-5-high", 100_000);
        assert!(!p.from_conv);
        assert_eq!(p.ratio, 1.4, "neon 的观测不应带偏 Claude 的初值");
    }

    #[test]
    fn 同一对话优先用上一轮的真实比例() {
        let _g = SERIAL.lock().unwrap();
        reset_for_test();
        observe("c1", "gemini-4-carbon-high", 200_000, 280_000);
        let p = predict("c1", "gemini-4-carbon", 300_000);
        assert!(p.from_conv);
        assert!((p.ratio - 1.4).abs() < 1e-9);
        assert_eq!(p.predicted, 420_000);
    }

    #[test]
    fn 比例被夹在合理区间且小估算不学习() {
        let _g = SERIAL.lock().unwrap();
        reset_for_test();
        observe("c2", "gemini-4-hydrogen", 100_000, 900_000);
        assert_eq!(predict("c2", "gemini-4-hydrogen", 100_000).ratio, RATIO_MAX);
        observe("c3", "gemini-4-hydrogen", 100_000, 50_000);
        assert_eq!(predict("c3", "gemini-4-hydrogen", 100_000).ratio, RATIO_MIN);
        observe("c4", "gemini-4-hydrogen", 5_000, 50_000);
        assert!(!predict("c4", "gemini-4-hydrogen", 5_000).from_conv);
    }

    #[test]
    fn 模型级平均随观测移动() {
        let _g = SERIAL.lock().unwrap();
        reset_for_test();
        for i in 0..50 {
            observe(&format!("m{i}"), "gemini-4-hydrogen", 100_000, 130_000);
        }
        let r = predict("新对话", "gemini-4-hydrogen", 100_000).ratio;
        assert!(r < 1.4 && r > 1.3, "滑动平均应收敛到 1.3 附近,实际 {r}");
    }
}
