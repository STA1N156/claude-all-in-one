//! 节奏随机化(2026-12-10):**我方自己加的、官方客户端没有固定节拍的行为**用两层对数正态分布,
//! 不让全池落在同一个固定值、也不让全池服从同一个分布。目前用在空闲退出上。
//!
//! - **为什么不用均匀分布**:均匀分布有硬上下限、直方图是平的,把全池的数据叠在一起一眼就能看出
//!   边界。人「多久不用就关掉」这类时长是右偏、按倍数变化的(有人习惯 10 分钟、有人 40 分钟),
//!   对数正态正好描述这种差异,而且没有硬边。
//! - **为什么分两层**:只有一层的话,每个号都服从同一个分布,全池仍是同一个统计指纹。第一层按号 ID
//!   定一个长期稳定的「习惯中位数」(号与号之间不同),第二层每次围绕这个中位数随机。
//! - **越界重抽,不截断**:截断会在边界堆出一个尖峰,本身又成了特征。
//!
//! 官方客户端本来就有固定节拍的行为(60s fetchConfig、每 6 拍跟一次的目录刷新)**不在这里、也不加
//! 抖动**:抓包里那是精确的 60.000s,加抖动反而成了「不是官方客户端」的特征(见 agy-wire `ctrl.go`)。

use std::time::Duration;

use sha2::{Digest, Sha256};

/// (0,1) 开区间的均匀随机数。熵取 uuid v4(workspace 已依赖 fast-rng,不为此引入 rand);
/// 避开 v4 固定的版本位(第 6 字节)和变体位(第 8 字节),凑满 64 个随机位。
fn unit_random() -> f64 {
    let b = uuid::Uuid::new_v4().into_bytes();
    unit_from_u64(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[7], b[9]]))
}

fn unit_from_u64(x: u64) -> f64 {
    ((x >> 11) as f64 + 0.5) / (1u64 << 53) as f64
}

/// 两个 (0,1) 均匀数 → 一个标准正态数(Box–Muller)。
fn box_muller(u1: f64, u2: f64) -> f64 {
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

fn std_normal() -> f64 {
    box_muller(unit_random(), unit_random())
}

/// 由号 ID 决定、长期不变的标准正态数(第一层:这个号的「习惯」)。`salt` 区分不同用途,
/// 同一个号在不同用途上的习惯互不相关。
fn account_normal(account_id: &str, salt: &str) -> f64 {
    let h = Sha256::digest(format!("{salt}\u{0}{account_id}").as_bytes());
    let a = u64::from_le_bytes(h[0..8].try_into().expect("sha256 有 32 字节"));
    let b = u64::from_le_bytes(h[8..16].try_into().expect("sha256 有 32 字节"));
    box_muller(unit_from_u64(a), unit_from_u64(b))
}

/// 一层对数正态分布的参数。`sigma` 是 ln 空间的标准差:0.5 ≈ 九成落在中位数的 0.44~2.3 倍。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LogNormal {
    pub sigma_between: f64,
    pub sigma_within: f64,
    pub min: Duration,
    pub max: Duration,
}

impl LogNormal {
    /// 这个号的习惯中位数 = 全池中位数 × e^(σ_between·z_号)。
    pub(crate) fn account_median(&self, base: Duration, account_id: &str, salt: &str) -> Duration {
        Duration::from_secs_f64(base.as_secs_f64() * (self.sigma_between * account_normal(account_id, salt)).exp())
    }

    /// 两层抽样:先取号的习惯中位数,再围绕它抽一次;落在 [min, max] 外就重抽。
    pub(crate) fn draw(&self, base: Duration, account_id: &str, salt: &str) -> Duration {
        let median = self.account_median(base, account_id, salt).as_secs_f64();
        let (lo, hi) = (self.min.as_secs_f64(), self.max.as_secs_f64());
        for _ in 0..64 {
            let v = median * (self.sigma_within * std_normal()).exp();
            if (lo..=hi).contains(&v) {
                return Duration::from_secs_f64(v);
            }
        }
        // 64 次都越界只可能是参数配错(中位数远在区间外),退回区间内最近的值。
        Duration::from_secs_f64(median.clamp(lo, hi))
    }
}

/// 空闲退出的分布。全池中位数由 `AGY_IDLE_EXIT_SECS` 定(缺省 25 分钟)。
/// σ 合计 √(0.5²+0.6²)≈0.78:不截断时平均约为中位数的 1.36 倍(≈34 分钟);[4 分钟, 3 小时] 重抽会削掉
/// 习惯偏长的号的上尾,实际平均略低,与旧的固定 30 分钟成本相当。
/// 下限 4 分钟(太短会让一段对话中途反复冷启动),上限 3 小时(长尾,开着不关的人)。
pub(crate) const IDLE_EXIT: LogNormal = LogNormal {
    sigma_between: 0.5,
    sigma_within: 0.6,
    min: Duration::from_secs(4 * 60),
    max: Duration::from_secs(3 * 60 * 60),
};

pub(crate) const IDLE_EXIT_SALT: &str = "agy-idle-exit";

/// 定时刷新额度的间隔(2026-12-11,用户要求「定期刷新,但要随机、别 4~5 分钟一次」)。
/// 一次刷新 = 号的进程没在跑时拉起它走一遍官方启动流程(启动流程里本来就查额度),相当于
/// 「用户打开一次客户端」;进程在跑就只读它现成的那份。
///
/// 全池中位数由 `AGY_QUOTA_REFRESH_SECS` 定(缺省 90 分钟,0 = 关闭)。σ 合计 √(0.4²+0.5²)≈0.64:
/// 九成号的单次间隔落在中位数的 0.35~2.9 倍(约 31 分钟 ~ 4.3 小时),平均约 1.23 倍。
/// 下限 15 分钟(不再出现旧版 4~5 分钟一轮的密度),上限 8 小时(长尾,很久才开一次客户端的人)。
pub(crate) const QUOTA_REFRESH: LogNormal = LogNormal {
    sigma_between: 0.4,
    sigma_within: 0.5,
    min: Duration::from_secs(15 * 60),
    max: Duration::from_secs(8 * 60 * 60),
};

/// 进程启动后每个号的**第一次**刷新:中位数 20 分钟,[1 分钟, 2 小时]。重启后管理台额度陆续
/// 填上,而不是几百个号同一时刻一起拉起。
/// **不按号定习惯**(σ_between = 0,整体 σ 放到号内):这只是我方重启的副产物,按号固定的话每次
/// 重启都是同一批号先刷新,多次重启后这个顺序本身可识别(审查 L4)。
pub(crate) const QUOTA_REFRESH_FIRST: LogNormal = LogNormal {
    sigma_between: 0.0,
    sigma_within: 0.72,
    min: Duration::from_secs(60),
    max: Duration::from_secs(2 * 60 * 60),
};

pub(crate) const QUOTA_REFRESH_FIRST_BASE: Duration = Duration::from_secs(20 * 60);
pub(crate) const DEFAULT_QUOTA_REFRESH_SECS: u64 = 90 * 60;
pub(crate) const QUOTA_REFRESH_SALT: &str = "agy-quota-refresh";

/// 全池中位数允许配置的范围:比抽样区间 [15 分钟, 8 小时] 窄一截,号的习惯中位数(σ_between 0.4)
/// 才不会大批落到区间外。若只夹到抽样区间本身,配成 15 分钟时一半抽样被拒、偏短习惯的号会频繁
/// 退回边界值,变回固定节拍(审查 M9)。
const QUOTA_REFRESH_BASE_RANGE: (Duration, Duration) = (Duration::from_secs(30 * 60), Duration::from_secs(4 * 60 * 60));

/// 全池刷新中位数(`None` = 关闭定时刷新)。入参 = `AGY_QUOTA_REFRESH_SECS` 原文;
/// 夹进 [30 分钟, 4 小时]。
pub(crate) fn quota_refresh_base(raw: Option<&str>) -> Option<Duration> {
    let secs = raw.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_QUOTA_REFRESH_SECS);
    if secs == 0 {
        return None;
    }
    Some(Duration::from_secs(secs).clamp(QUOTA_REFRESH_BASE_RANGE.0, QUOTA_REFRESH_BASE_RANGE.1))
}

/// 给这个号抽「距下一次刷新额度多久」。`first` 见 [`QUOTA_REFRESH_FIRST`]。
pub(crate) fn draw_quota_refresh(base: Duration, account_id: &str, first: bool) -> Duration {
    if first {
        QUOTA_REFRESH_FIRST.draw(QUOTA_REFRESH_FIRST_BASE, account_id, QUOTA_REFRESH_SALT)
    } else {
        QUOTA_REFRESH.draw(base, account_id, QUOTA_REFRESH_SALT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ln_stats(xs: &[f64]) -> (f64, f64) {
        let ls: Vec<f64> = xs.iter().map(|x| x.ln()).collect();
        let mean = ls.iter().sum::<f64>() / ls.len() as f64;
        let var = ls.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / (ls.len() - 1) as f64;
        (mean, var.sqrt())
    }

    #[test]
    fn 号的习惯中位数稳定且号与号不同() {
        let base = Duration::from_secs(1500);
        let a1 = IDLE_EXIT.account_median(base, "agy-a", IDLE_EXIT_SALT);
        let a2 = IDLE_EXIT.account_median(base, "agy-a", IDLE_EXIT_SALT);
        let b = IDLE_EXIT.account_median(base, "agy-b", IDLE_EXIT_SALT);
        assert_eq!(a1, a2, "同一个号的习惯不随时间变");
        assert_ne!(a1, b, "不同号的习惯不同");
        assert_ne!(
            IDLE_EXIT.account_median(base, "agy-a", "other-use"),
            a1,
            "不同用途的习惯互不相关"
        );
        // 全池的习惯中位数:ln 均值≈ln(base)、ln 标准差≈σ_between。
        let medians: Vec<f64> = (0..4000)
            .map(|i| IDLE_EXIT.account_median(base, &format!("agy-{i}"), IDLE_EXIT_SALT).as_secs_f64())
            .collect();
        let (m, s) = ln_stats(&medians);
        assert!((m - base.as_secs_f64().ln()).abs() < 0.05, "ln 均值 {m}");
        assert!((s - IDLE_EXIT.sigma_between).abs() < 0.05, "ln 标准差 {s}");
    }

    #[test]
    fn 每次抽样围绕号的习惯且落在区间内() {
        let base = Duration::from_secs(1500);
        let bounded: Vec<f64> =
            (0..3000).map(|_| IDLE_EXIT.draw(base, "agy-x", IDLE_EXIT_SALT).as_secs_f64()).collect();
        assert!(bounded.iter().all(|&v| (240.0..=10800.0).contains(&v)), "越界要重抽");
        // 统计形状用宽区间看(窄区间会削掉尾巴,标准差偏小)。
        let wide = LogNormal { min: Duration::from_secs(1), max: Duration::from_secs(10_000_000), ..IDLE_EXIT };
        let median = wide.account_median(base, "agy-x", IDLE_EXIT_SALT).as_secs_f64();
        let draws: Vec<f64> = (0..6000).map(|_| wide.draw(base, "agy-x", IDLE_EXIT_SALT).as_secs_f64()).collect();
        let (m, s) = ln_stats(&draws);
        assert!((m - median.ln()).abs() < 0.05, "ln 均值 {m} vs 习惯 {}", median.ln());
        assert!((s - IDLE_EXIT.sigma_within).abs() < 0.06, "ln 标准差 {s}");
        // 不是均匀分布:中位数附近的密度远高于两端(对数正态是单峰的)。
        let near = draws.iter().filter(|&&v| (v / median).ln().abs() < 0.3).count();
        let far = draws.iter().filter(|&&v| (v / median).ln().abs() > 1.2).count();
        assert!(near > 3 * far, "单峰:近 {near} / 远 {far}");
        // 没有固定值:抽 6000 次几乎不重复。
        let mut uniq: Vec<u64> = draws.iter().map(|v| (v * 1000.0) as u64).collect();
        uniq.sort_unstable();
        uniq.dedup();
        assert!(uniq.len() > 5900);
    }

    #[test]
    fn 额度刷新间隔随机错开且不再是4到5分钟一轮() {
        assert_eq!(quota_refresh_base(None), Some(Duration::from_secs(90 * 60)));
        assert_eq!(quota_refresh_base(Some("0")), None, "0 = 关闭");
        assert_eq!(quota_refresh_base(Some("60")), Some(Duration::from_secs(30 * 60)), "太小夹回 30 分钟");
        assert_eq!(quota_refresh_base(Some("99999")), Some(Duration::from_secs(4 * 3600)), "太大夹回 4 小时");
        assert_eq!(quota_refresh_base(Some("x")), Some(Duration::from_secs(90 * 60)), "写错按缺省");
        let base = quota_refresh_base(None).unwrap();
        // 全池:每个号抽一次,看分布形状。
        let draws: Vec<f64> =
            (0..4000).map(|i| draw_quota_refresh(base, &format!("agy-{i}"), false).as_secs_f64()).collect();
        assert!(draws.iter().all(|&v| (900.0..=28800.0).contains(&v)), "落在 [15 分钟, 8 小时]");
        let mut sorted = draws.clone();
        sorted.sort_by(f64::total_cmp);
        let median = sorted[sorted.len() / 2];
        assert!((5130.0..5670.0).contains(&median), "全池中位数约 90 分钟(±5%),实际 {median}");
        let (_, s) = ln_stats(&draws);
        assert!((0.5..0.75).contains(&s), "号间 + 号内两层合计的 ln 标准差 {s}");
        // 不是固定节拍:4000 次几乎没有相同的值;4~5 分钟的旧节拍一个都不该出现。
        let mut uniq: Vec<u64> = draws.iter().map(|v| (v * 1000.0) as u64).collect();
        uniq.sort_unstable();
        uniq.dedup();
        assert!(uniq.len() > 3950);
        assert!(draws.iter().all(|&v| v >= 900.0));
        // 首次刷新:更短但同样错开,大多在一小时内。
        let first: Vec<f64> =
            (0..4000).map(|i| draw_quota_refresh(base, &format!("agy-{i}"), true).as_secs_f64()).collect();
        assert!(first.iter().all(|&v| (60.0..=7200.0).contains(&v)));
        // 对数正态(中位数 20 分钟、σ 0.72):一小时内约 94%、两分钟内约 0.1%;
        // 换成 [1 分钟, 2 小时] 的均匀分布则分别约 50%、0.8%,这两条断言都会失败。
        let within_hour = first.iter().filter(|&&v| v <= 3600.0).count();
        assert!(within_hour > 3600, "首次刷新大多在一小时内:{within_hour}/4000");
        let early = first.iter().filter(|&&v| v <= 120.0).count();
        assert!(early < 15, "不会重启后一拥而上:两分钟内 {early}/4000");
        let mut fs = first.clone();
        fs.sort_by(f64::total_cmp);
        assert!((1110.0..1290.0).contains(&fs[fs.len() / 2]), "首次中位数约 20 分钟,实际 {}", fs[fs.len() / 2]);
        // 首次不按号固定:同一个号两次重启抽到的值不相关(看 4000 个号两轮的秩相关近似 0)。
        let again: Vec<f64> =
            (0..4000).map(|i| draw_quota_refresh(base, &format!("agy-{i}"), true).as_secs_f64()).collect();
        let pairs: Vec<(f64, f64)> = first.iter().copied().zip(again.iter().copied()).collect();
        let (ma, mb) = (first.iter().map(|v| v.ln()).sum::<f64>() / 4000.0, again.iter().map(|v| v.ln()).sum::<f64>() / 4000.0);
        let cov: f64 = pairs.iter().map(|(a, b)| (a.ln() - ma) * (b.ln() - mb)).sum::<f64>() / 4000.0;
        let (sa, sb) = (ln_stats(&first).1, ln_stats(&again).1);
        assert!((cov / (sa * sb)).abs() < 0.08, "两次重启的首次刷新应不相关,相关系数 {}", cov / (sa * sb));
    }

    #[test]
    fn 越界重抽不在边界堆尖峰() {
        // 中位数贴着下限:截断的话会有大量样本正好等于下限。
        let tight = LogNormal { sigma_between: 0.0, sigma_within: 0.6, min: Duration::from_secs(240), max: Duration::from_secs(10800) };
        let draws: Vec<f64> =
            (0..4000).map(|_| tight.draw(Duration::from_secs(250), "agy-y", "t").as_secs_f64()).collect();
        let at_floor = draws.iter().filter(|&&v| v < 240.5).count();
        assert!(at_floor < 40, "下限处 {at_floor} 个,疑似被截断堆积");
        assert!(draws.iter().all(|&v| v >= 240.0));
    }
}
