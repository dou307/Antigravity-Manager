use crate::models::Account;
use crate::models::QuotaData;
use crate::modules::{account, config, integration, logger, process};
use once_cell::sync::Lazy;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 紧急切号防抖/冷却时间：120 秒
const AUTO_SWITCH_COOLDOWN_SECS: u64 = 120;
/// 非紧急 Magpie 智能均衡切号最小驻留时间（仿 stays=auto 缓存粘性）：15 分钟
const SMART_BALANCE_COOLDOWN_SECS: u64 = 15 * 60;
/// 检测到用户在 GUI 手动切号后的保护期：30 分钟（除非账号跌破 5% 紧急线）
const MANUAL_OVERRIDE_GRACE_SECS: u64 = 30 * 60;

const WEEK_SECS: f64 = 7.0 * 24.0 * 3600.0;
const SHORT_SECS: f64 = 5.0 * 3600.0;
const HARD_LOW_5H_FRAC: f64 = 0.12;
const HARD_EXHAUSTED_FRAC: f64 = 0.05;
const MIN_USABLE_FRAC: f64 = 0.02;
const HYSTERESIS_RATIO: f64 = 1.35;
const HYSTERESIS_DELTA: f64 = 0.25;

#[derive(Default)]
struct SmartSwitchRuntimeState {
    last_switch_at: Option<Instant>,
    last_seen_account_id: Option<String>,
    manual_grace_until: Option<Instant>,
}

/// 记录智能切号状态与防震荡冷却锁
static SMART_SWITCH_STATE: Lazy<Mutex<SmartSwitchRuntimeState>> =
    Lazy::new(|| Mutex::new(SmartSwitchRuntimeState::default()));

/// 提取指定模型大类（Gemini 或 第三方模型/Claude）的有效可用配额百分比 (0-100)
/// 同时考虑周窗口与 5h 窗口，取两者较小值（修复原先周额度掉到 20% 却只看 5h 桶的缺陷）
pub fn get_category_percentage(quota: &QuotaData, category: &str) -> Option<i32> {
    let cat = category.to_lowercase();
    let is_claude = cat.contains("claude") || cat.contains("gpt") || cat.contains("third");
    let is_gemini = cat.contains("gemini") || (!is_claude && cat == "gemini");

    // 1. 优先从双窗口 quota_groups 提取
    if let Some(ref groups) = quota.quota_groups {
        let known_codenames: Vec<String> = quota
            .models
            .iter()
            .filter_map(|m| {
                let nl = m.name.trim().to_lowercase();
                if nl.contains("-disabled") || nl.ends_with("_disabled") {
                    None
                } else {
                    crate::proxy::common::model_mapping::extract_gemini4_codename(&nl)
                }
            })
            .collect();
        for group in groups {
            let is_dedicated_g4 = group.dedicated_g4_codename(&known_codenames).is_some();
            if is_dedicated_g4 {
                continue;
            }
            let is_3p = group.is_third_party();
            let is_target = if is_claude {
                is_3p
            } else if is_gemini {
                !is_3p
            } else {
                false
            };

            if is_target {
                let now_ts = chrono::Utc::now().timestamp();
                let weekly_pct = group
                    .buckets
                    .iter()
                    .find(|b| {
                        let win = format!("{} {}", b.window, b.bucket_id).to_lowercase();
                        (win.contains("week") || win.contains("7d")) && !b.is_expired(now_ts)
                    })
                    .map(|b| {
                        if b.remaining_fraction <= 0.05 {
                            0
                        } else {
                            (b.remaining_fraction * 100.0).round() as i32
                        }
                    });

                let five_hour_pct = group
                    .buckets
                    .iter()
                    .find(|b| {
                        let win = format!("{} {}", b.window, b.bucket_id).to_lowercase();
                        (win.contains("5h") || win.contains("hour")) && !b.is_expired(now_ts)
                    })
                    .map(|b| (b.remaining_fraction * 100.0).round() as i32);

                match (weekly_pct, five_hour_pct) {
                    (Some(w), Some(h)) => return Some(w.min(h)),
                    (Some(w), None) => return Some(w),
                    (None, Some(h)) => return Some(h),
                    (None, None) => {}
                }
            }
        }
    }

    // 2. 回退到单模型 models 列表
    if is_gemini {
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini-pro"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini-flash"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gemini"))
        {
            return Some(m.percentage);
        }
    } else if is_claude {
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("claude"))
        {
            return Some(m.percentage);
        }
        if let Some(m) = quota
            .models
            .iter()
            .find(|m| m.name.to_lowercase().contains("gpt"))
        {
            return Some(m.percentage);
        }
    }

    None
}

/// 查找指定模型在配额中的有效剩余百分比 (0-100)
pub fn find_model_percentage(quota: &QuotaData, model_pattern: &str) -> Option<i32> {
    let pat = model_pattern.to_lowercase();

    // 0. 若为大类分类（gemini 或 claude/third_party），直接按算力池大类聚合计算
    if pat == "gemini" || pat == "claude" || pat == "third_party" || pat == "third" {
        return get_category_percentage(quota, &pat);
    }

    // 1. 双窗口周配额检查 (quota_groups 熔断)
    //    若对应分类的周配额已耗尽 (<= 0.01)，则无论 5h 剩余多少，该模型均视为耗尽 (0%)
    if let Some(ref groups) = quota.quota_groups {
        let now_ts = chrono::Utc::now().timestamp();
        let is_gemini_pat = pat.contains("gemini");
        let is_claude_pat = pat.contains("claude") || pat.contains("gpt") || pat.contains("3p");
        let pat_codename = crate::proxy::common::model_mapping::extract_gemini4_codename(&pat);
        let known_codenames: Vec<String> = quota
            .models
            .iter()
            .filter_map(|m| {
                crate::proxy::common::model_mapping::extract_gemini4_codename(
                    &m.name.to_lowercase(),
                )
            })
            .collect();

        for group in groups {
            let group_codename = group.dedicated_g4_codename(&known_codenames);
            let matches_group = if let Some(ref gcode) = group_codename {
                // Dedicated G4 group (e.g. Gemini 4 Argon) only constrains models with that exact codename
                pat_codename.as_deref() == Some(gcode.as_str())
            } else if is_claude_pat {
                group.is_third_party()
            } else if is_gemini_pat {
                !group.is_third_party()
            } else {
                false
            };

            if matches_group {
                for bucket in &group.buckets {
                    let win = format!("{} {}", bucket.window, bucket.bucket_id).to_lowercase();
                    if (win.contains("week") || win.contains("7d"))
                        && !bucket.is_expired(now_ts)
                        && bucket.remaining_fraction <= 0.01
                    {
                        return Some(0);
                    }
                }
            }
        }
    }

    // 2. 查找模型列表中的百分比
    // 2.1 精确匹配
    if let Some(m) = quota.models.iter().find(|m| m.name.to_lowercase() == pat) {
        return Some(m.percentage);
    }

    // 2.2 子串包含匹配 (如 model_pattern = "gemini-3.8-flash" 匹配 "gemini-3.8-flash-high")
    if let Some(m) = quota
        .models
        .iter()
        .find(|m| m.name.to_lowercase().contains(&pat))
    {
        return Some(m.percentage);
    }

    // 2.3 反向包含匹配 (如 model.name = "gemini-3.8-flash" 包含在 "gemini-3.8-flash-tiered" 中)
    if let Some(m) = quota
        .models
        .iter()
        .find(|m| pat.contains(&m.name.to_lowercase()))
    {
        return Some(m.percentage);
    }

    None
}

/// 判断账号是否已被判定为“配额耗尽/不可用”
///
/// * `threshold`: 触发阈值百分比 (0-99)。当监控模型配额 <= threshold 时判定为耗尽
/// * `monitored_models`: 监控模型列表。若非空，任一监控模型低于阈值即判定为耗尽；若为空，则全部核心模型归零才触发
pub fn is_account_depleted(account: &Account, threshold: i32, monitored_models: &[String]) -> bool {
    // 1. 禁用或封禁；验证锁按 until 判断，过期后不再判死。
    if account.disabled
        || account.banned
        || account.is_validation_block_active(chrono::Utc::now().timestamp())
    {
        return true;
    }

    // 2. 无配额数据时不盲目判定为耗尽，避免未初始化时被误切
    let Some(ref q) = account.quota else {
        return false;
    };

    // 3. 403 访问被拒
    if q.is_forbidden {
        return true;
    }

    // 4. 模型级 403：只有所有监控模型都被冻结时才判定整号耗尽；
    //    未配置监控模型时不因单个模型冻结而整号判死。
    if !account.forbidden_models.is_empty()
        && !monitored_models.is_empty()
        && monitored_models
            .iter()
            .all(|model| account.is_model_forbidden(model))
    {
        return true;
    }

    // 5. 用户指定了监控模型：任一监控模型额度 <= threshold 即触发
    if !monitored_models.is_empty() {
        for model_id in monitored_models {
            if let Some(pct) = find_model_percentage(q, model_id) {
                if pct <= threshold {
                    return true;
                }
            }
        }
        return false;
    }

    // 6. 默认回退逻辑：未指定监控模型时，检查所有 Gemini 核心模型
    let gemini_models: Vec<_> = q
        .models
        .iter()
        .filter(|m| {
            let name = m.name.to_lowercase();
            name.contains("gemini")
        })
        .collect();

    if !gemini_models.is_empty() {
        let has_available_gemini = gemini_models.iter().any(|m| m.percentage > threshold);
        if !has_available_gemini {
            return true;
        }
    } else if !q.models.is_empty() {
        let has_any = q.models.iter().any(|m| m.percentage > threshold);
        if !has_any {
            return true;
        }
    } else if let Some(pct) = get_category_percentage(q, "gemini") {
        if pct <= threshold {
            return true;
        }
    }

    false
}

/// 判定账号是否为合作伙伴促销限权号（例如 Jio Google One 仅开放 Gemini 4 Hydrogen，无 Neon/Claude）
pub fn is_limited_4h_only(quota: &QuotaData) -> bool {
    let mut has_full_entitlement = false;
    let mut explicitly_hydrogen_only = false;

    if let Some(ref groups) = quota.quota_groups {
        for g in groups {
            let dname = g.display_name.to_lowercase();
            let desc = g.description.as_deref().unwrap_or("").to_lowercase();
            if dname.contains("claude")
                || dname.contains("3p")
                || desc.contains("neon")
                || desc.contains("claude")
            {
                has_full_entitlement = true;
            }
            if desc.contains("hydrogen") && !desc.contains("neon") && !desc.contains("carbon") {
                explicitly_hydrogen_only = true;
            }
        }
    }

    if !has_full_entitlement {
        for m in &quota.models {
            let nl = m.name.to_lowercase();
            if nl.contains("gemini-4-neon") || nl.contains("claude-") {
                has_full_entitlement = true;
                break;
            }
        }
    }

    if has_full_entitlement {
        return false;
    }

    explicitly_hydrogen_only
        || quota
            .models
            .iter()
            .any(|m| m.name.to_lowercase().contains("gemini-4-hydrogen"))
}

#[derive(Debug, Clone, Copy)]
pub struct SmartBucketMetrics {
    pub rem: f64,
    pub hours_left: f64,
    pub pace: f64,
}

#[derive(Debug, Clone)]
pub struct SmartAccountEval {
    pub eligible: bool,
    pub score: f64,
    pub gem_weekly: SmartBucketMetrics,
    pub gem_5h: SmartBucketMetrics,
    pub cl_weekly: SmartBucketMetrics,
    pub week_low: bool,
    pub short_low: bool,
    pub hard_exhausted: bool,
    pub limited_4h_only: bool,
}

fn parse_bucket_metrics(
    bucket: Option<&crate::models::quota::QuotaBucket>,
    window_secs: f64,
    now_ts: i64,
    default_rem: f64,
) -> SmartBucketMetrics {
    let Some(b) = bucket else {
        return SmartBucketMetrics {
            rem: default_rem,
            hours_left: window_secs / 3600.0,
            pace: default_rem,
        };
    };

    let rem = b.remaining_fraction.clamp(0.0, 1.0);
    let trimmed = b.reset_time.trim();
    let time_left = if trimmed.is_empty() {
        window_secs
    } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        let diff = (dt.timestamp() - now_ts) as f64;
        if diff <= 0.0 {
            window_secs
        } else {
            diff.clamp(60.0, window_secs)
        }
    } else {
        window_secs
    };
    let time_frac = time_left / window_secs;
    let min_time_frac = if window_secs >= WEEK_SECS { 0.03 } else { 0.05 };
    let pace = rem / time_frac.max(min_time_frac);

    SmartBucketMetrics {
        rem,
        hours_left: time_left / 3600.0,
        pace,
    }
}

/// 仿 Magpie `routing=smart` 策略计算账号健康度与 pace 评分
/// - pace = 剩余额度比例 / 距离重置时间占比：优先消耗快重置且富余的号（防过期浪费）
/// - weekLow：周额度低于阈值（或接近阈值且 pace < 0.75）主动避让，避免把单个号打穿
/// - 5hLow：5h 窗口 <= 12% 提前切走，避免撞 429
/// - 4H-only (Jio)：识别并降权至兜底梯队，不抢占完整 PRO (Neon/Carbon/Claude) 号
pub fn evaluate_smart_account(
    acc: &Account,
    threshold_pct: i32,
    now_ts: i64,
) -> SmartAccountEval {
    let default_zero = SmartBucketMetrics {
        rem: 0.0,
        hours_left: WEEK_SECS / 3600.0,
        pace: 0.0,
    };
    let default_full_5h = SmartBucketMetrics {
        rem: 1.0,
        hours_left: SHORT_SECS / 3600.0,
        pace: 1.0,
    };

    if acc.disabled || acc.banned || acc.is_validation_block_active(now_ts) {
        return SmartAccountEval {
            eligible: false,
            score: -1.0,
            gem_weekly: default_zero.clone(),
            gem_5h: default_full_5h,
            cl_weekly: default_zero,
            week_low: true,
            short_low: false,
            hard_exhausted: true,
            limited_4h_only: false,
        };
    }

    let Some(ref q) = acc.quota else {
        return SmartAccountEval {
            eligible: false,
            score: -1.0,
            gem_weekly: default_zero.clone(),
            gem_5h: default_full_5h,
            cl_weekly: default_zero,
            week_low: false,
            short_low: false,
            hard_exhausted: false,
            limited_4h_only: false,
        };
    };

    if q.is_forbidden {
        return SmartAccountEval {
            eligible: false,
            score: -1.0,
            gem_weekly: default_zero.clone(),
            gem_5h: default_full_5h,
            cl_weekly: default_zero,
            week_low: true,
            short_low: false,
            hard_exhausted: true,
            limited_4h_only: false,
        };
    }

    let mut gem_weekly_bucket: Option<&crate::models::quota::QuotaBucket> = None;
    let mut gem_5h_bucket: Option<&crate::models::quota::QuotaBucket> = None;
    let mut cl_weekly_bucket: Option<&crate::models::quota::QuotaBucket> = None;

    if let Some(ref groups) = q.quota_groups {
        let known_codenames: Vec<String> = q
            .models
            .iter()
            .filter_map(|m| {
                crate::proxy::common::model_mapping::extract_gemini4_codename(
                    &m.name.to_lowercase(),
                )
            })
            .collect();
        for g in groups {
            if g.dedicated_g4_codename(&known_codenames).is_some() {
                continue;
            }
            let is_3p = g.is_third_party();
            for b in &g.buckets {
                let win = format!("{} {}", b.window, b.bucket_id).to_lowercase();
                let is_week = win.contains("week") || win.contains("7d");
                let is_5h = win.contains("5h") || win.contains("hour");
                if !is_3p {
                    if is_week && gem_weekly_bucket.is_none() {
                        gem_weekly_bucket = Some(b);
                    } else if is_5h && gem_5h_bucket.is_none() {
                        gem_5h_bucket = Some(b);
                    }
                } else if is_week && cl_weekly_bucket.is_none() {
                    cl_weekly_bucket = Some(b);
                }
            }
        }
    }

    let fallback_gem_rem = get_category_percentage(q, "gemini")
        .map(|p| (p as f64) / 100.0)
        .unwrap_or(0.0);
    let fallback_cl_rem = get_category_percentage(q, "claude")
        .map(|p| (p as f64) / 100.0)
        .unwrap_or(0.0);

    let gem_weekly = parse_bucket_metrics(gem_weekly_bucket, WEEK_SECS, now_ts, fallback_gem_rem);
    let gem_5h = parse_bucket_metrics(gem_5h_bucket, SHORT_SECS, now_ts, 1.0);
    let cl_weekly = parse_bucket_metrics(cl_weekly_bucket, WEEK_SECS, now_ts, fallback_cl_rem);

    let gem_eff = gem_weekly.rem.min(gem_5h.rem);
    let limited_4h = is_limited_4h_only(q);

    if gem_eff <= MIN_USABLE_FRAC {
        return SmartAccountEval {
            eligible: false,
            score: -1.0,
            gem_weekly,
            gem_5h,
            cl_weekly,
            week_low: true,
            short_low: gem_5h.rem <= HARD_LOW_5H_FRAC,
            hard_exhausted: true,
            limited_4h_only: limited_4h,
        };
    }

    let week_low_frac = (threshold_pct.clamp(5, 50) as f64) / 100.0;
    let soft_week_low_frac = (week_low_frac + 0.10).min(0.40);
    let week_low = gem_weekly.rem <= week_low_frac
        || (gem_weekly.rem <= soft_week_low_frac && gem_weekly.pace < 0.75);
    let short_low = gem_5h.rem <= HARD_LOW_5H_FRAC;
    let hard_exhausted = gem_eff <= HARD_EXHAUSTED_FRAC;

    let tier_mult = match q
        .subscription_tier
        .as_deref()
        .unwrap_or("")
        .to_uppercase()
        .as_str()
    {
        "ULTRA" => 1.35,
        "PRO" | "ENTERPRISE" => 1.0,
        "PLUS" => 0.85,
        _ => 0.60,
    };

    let score = if limited_4h {
        // 合作伙伴限权 4H 号降到兜底梯队，绝不抢占完整 PRO 号
        0.05 + gem_weekly.pace.min(3.0) * 0.03
    } else if short_low {
        gem_5h.rem * 0.25
    } else if week_low {
        gem_weekly.pace.min(1.0) * 0.45 + gem_weekly.rem * 0.25
    } else {
        let w_term = gem_weekly.pace.min(6.0) * 0.70;
        let s_term = gem_5h.pace.min(3.0) * 0.15;
        let c_term = if cl_weekly.rem > 0.05 {
            cl_weekly.pace.min(4.0) * 0.15
        } else {
            0.0
        };
        (w_term + s_term + c_term) * tier_mult
    };

    SmartAccountEval {
        eligible: true,
        score,
        gem_weekly,
        gem_5h,
        cl_weekly,
        week_low,
        short_low,
        hard_exhausted,
        limited_4h_only: limited_4h,
    }
}

/// 将脱敏后的智能切号状态快照落盘到 ~/.antigravity_tools/smart-switch-status.json 供随时排查
fn write_smart_switch_status_snapshot(
    evals: &[(&Account, SmartAccountEval)],
    active_id: &str,
    decision: &str,
    threshold: i32,
) {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let status_path = home
        .join(".antigravity_tools")
        .join("smart-switch-status.json");
    let accounts_json: Vec<serde_json::Value> = evals
        .iter()
        .map(|(acc, ev)| {
            let short_id: String = acc.id.chars().take(8).collect();
            let tier = if ev.limited_4h_only {
                "PRO(4H)".to_string()
            } else {
                acc.quota
                    .as_ref()
                    .and_then(|q| q.subscription_tier.clone())
                    .unwrap_or_else(|| "UNKNOWN".to_string())
            };
            serde_json::json!({
                "id": short_id,
                "tier": tier,
                "eligible": ev.eligible,
                "limited_4h_only": ev.limited_4h_only,
                "score": (ev.score * 100.0).round() / 100.0,
                "week_low": ev.week_low,
                "short_low": ev.short_low,
                "gemini_weekly_pct": (ev.gem_weekly.rem * 1000.0).round() / 10.0,
                "gemini_weekly_pace": (ev.gem_weekly.pace * 100.0).round() / 100.0,
                "gemini_weekly_hours_left": (ev.gem_weekly.hours_left * 10.0).round() / 10.0,
                "gemini_5h_pct": (ev.gem_5h.rem * 1000.0).round() / 10.0,
                "claude_weekly_pct": (ev.cl_weekly.rem * 1000.0).round() / 10.0,
            })
        })
        .collect();

    let active_short: String = active_id.chars().take(8).collect();
    let payload = serde_json::json!({
        "updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "policy": "magpie-pace-smart-native",
        "threshold_pct": threshold,
        "active_account": active_short,
        "decision": decision,
        "accounts": accounts_json,
    });
    if let Ok(s) = serde_json::to_string_pretty(&payload) {
        let tmp = status_path.with_extension("json.tmp");
        if std::fs::write(&tmp, &s).is_ok() {
            let _ = std::fs::rename(&tmp, &status_path);
        }
    }
}

/// 计算候选账号的优选评分（分值越高越优先）
pub fn calculate_candidate_score(account: &Account, monitored_models: &[String]) -> i64 {
    let mut score: i64 = 0;

    // 1. 订阅等级梯队 (Tier Priority)
    if let Some(ref q) = account.quota {
        if let Some(ref tier) = q.subscription_tier {
            match tier.to_uppercase().as_str() {
                "ULTRA" => score += 2000,
                "PRO" | "ENTERPRISE" => score += 1000,
                "PLUS" => score += 500,
                _ => {}
            }
        }
        // Jio 等仅 4H 限权号降权，避免压过完整 PRO 号
        if is_limited_4h_only(q) {
            score -= 900;
        }
        // 若存在双窗口 quota_groups，融合 Magpie pace 评分
        if q.quota_groups.as_ref().is_some_and(|g| !g.is_empty()) {
            let ev = evaluate_smart_account(account, 20, chrono::Utc::now().timestamp());
            if ev.eligible {
                score += (ev.score * 100.0).round() as i64;
            }
        }
    }

    // 2. 监控模型配额加权评分
    if let Some(ref q) = account.quota {
        if !monitored_models.is_empty() {
            let mut monitored_sum = 0i64;
            let mut count = 0i64;
            for model_id in monitored_models {
                if let Some(pct) = find_model_percentage(q, model_id) {
                    monitored_sum += pct as i64;
                    count += 1;
                }
            }
            if count > 0 {
                score += monitored_sum / count;
            } else {
                let max_pct = q
                    .models
                    .iter()
                    .map(|m| m.percentage)
                    .max()
                    .or_else(|| get_category_percentage(q, "gemini"))
                    .unwrap_or(0);
                score += max_pct as i64;
            }
        } else {
            let max_pct = q
                .models
                .iter()
                .map(|m| m.percentage)
                .max()
                .or_else(|| get_category_percentage(q, "gemini"))
                .unwrap_or(0);
            score += max_pct as i64;
        }
    }

    // 3. LRU 破局机制：优先选择最久未使用的账号
    let last_used = account.last_used;
    let now = chrono::Utc::now().timestamp();
    let idle_hours = ((now - last_used).max(0) / 3600).min(100);
    score += idle_hours;

    score
}

/// 从所有账号中挑选当前最适合经典款切换的候选账号
pub fn find_best_candidate(
    current_id: &str,
    accounts: &[Account],
    threshold: i32,
    monitored_models: &[String],
) -> Option<Account> {
    let now = chrono::Utc::now().timestamp();
    accounts
        .iter()
        .filter(|acc| {
            acc.id != current_id
                && !acc.disabled
                && !acc.banned
                && !acc.is_validation_block_active(now)
                && !is_account_depleted(acc, threshold, monitored_models)
        })
        .max_by_key(|acc| calculate_candidate_score(acc, monitored_models))
        .cloned()
}

/// 检查并执行 Magpie 同款智能配额自动热切换（同时支持经典款桌面端与 T3 Code 无头模式）
pub async fn check_and_auto_switch_classic(
    proxy_state: &crate::commands::proxy::ProxyServiceState,
    app_handle: Option<&tauri::AppHandle>,
) -> Result<Option<String>, String> {
    // 1. 配置检查
    let Ok(cfg) = config::load_app_config() else {
        return Ok(None);
    };

    let switch_config = if cfg.classic_auto_switch.enabled {
        cfg.classic_auto_switch
    } else if cfg.auto_switch_classic_depleted {
        crate::models::config::ClassicAutoSwitchConfig {
            enabled: true,
            threshold_percentage: 20,
            monitored_models: vec!["gemini".to_string(), "claude".to_string()],
        }
    } else {
        return Ok(None);
    };

    let threshold = (switch_config.threshold_percentage as i32).max(1);
    let monitored_models = &switch_config.monitored_models;

    // 2. 运行态检查：经典款正在运行 OR 本机已接入 T3 Code Antigravity 隔离目录时均执行智能调度
    let classic_running = process::is_antigravity_running(None);
    let t3_active = integration::has_t3_code_antigravity_profile();
    if !classic_running && !t3_active {
        return Ok(None);
    }

    // 3. 获取当前生效的账号 ID（兼容用户通过 CLI / agy 手动切号，避免被旧 classic 记录遮蔽）
    let status = account::detect_active_clients_status()?;
    let index_meta = account::load_account_index().ok();
    let last_target = index_meta
        .as_ref()
        .and_then(|idx| idx.current_target_ide.as_deref());
    let prefer_agy = last_target == Some("agy") || !classic_running;
    let current_classic_id = if prefer_agy {
        status
            .agy_account_id
            .or(status.classic_account_id)
            .or_else(|| index_meta.as_ref().and_then(|idx| idx.current_account_id.clone()))
    } else {
        status
            .classic_account_id
            .or(status.agy_account_id)
            .or_else(|| index_meta.as_ref().and_then(|idx| idx.current_account_id.clone()))
    };
    let Some(current_classic_id) = current_classic_id else {
        return Ok(None);
    };

    let accounts = account::list_accounts()?;
    let now_ts = chrono::Utc::now().timestamp();
    let now_inst = Instant::now();

    // 4. 检测手动切号保护期与冷却状态
    let (in_urgent_cooldown, in_balance_cooldown, in_manual_grace) = {
        let mut st = SMART_SWITCH_STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref prev_id) = st.last_seen_account_id {
            if prev_id != &current_classic_id {
                // 用户在 GUI 手动切换了其他账号，给予 30 分钟保护期
                st.manual_grace_until =
                    Some(now_inst + Duration::from_secs(MANUAL_OVERRIDE_GRACE_SECS));
                st.last_switch_at = Some(now_inst);
                logger::log_info(&format!(
                    "[SmartAutoSwitch] Detected manual account switch -> {}, granting {}m manual grace.",
                    current_classic_id,
                    MANUAL_OVERRIDE_GRACE_SECS / 60
                ));
            }
        }
        st.last_seen_account_id = Some(current_classic_id.clone());

        let urgent_cd = st
            .last_switch_at
            .is_some_and(|t| t.elapsed().as_secs() < AUTO_SWITCH_COOLDOWN_SECS);
        let balance_cd = st
            .last_switch_at
            .is_some_and(|t| t.elapsed().as_secs() < SMART_BALANCE_COOLDOWN_SECS);
        let manual_grace = st.manual_grace_until.is_some_and(|u| now_inst < u);
        (urgent_cd, balance_cd, manual_grace)
    };

    // 5. 使用 Magpie Smart Pace 策略对全部账号评分排序
    let mut evals: Vec<(&Account, SmartAccountEval)> = accounts
        .iter()
        .map(|acc| (acc, evaluate_smart_account(acc, threshold, now_ts)))
        .collect();
    evals.sort_by(|a, b| {
        b.1.eligible
            .cmp(&a.1.eligible)
            .then_with(|| {
                b.1.score
                    .partial_cmp(&a.1.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let current_pair = evals.iter().find(|(a, _)| a.id == current_classic_id);
    let best_pair = evals.iter().find(|(_, ev)| ev.eligible);

    let Some((best_acc, best_ev)) = best_pair else {
        write_smart_switch_status_snapshot(&evals, &current_classic_id, "no_eligible_account", threshold);
        logger::log_warn("[SmartAutoSwitch] All available accounts in pool are depleted/ineligible.");
        return Ok(None);
    };

    if best_acc.id == current_classic_id {
        let reason = format!(
            "already_best(score={:.2},wk_pace={:.2})",
            best_ev.score, best_ev.gem_weekly.pace
        );
        write_smart_switch_status_snapshot(&evals, &current_classic_id, &reason, threshold);
        return Ok(None);
    }

    // 6. 决策：是否需要切换至 best_acc
    let (should_switch, switch_reason, notify_reason) = match current_pair {
        None => (
            true,
            format!("current_missing->{}", best_acc.id),
            "当前账号已失效".to_string(),
        ),
        Some((cur_acc, cur_ev)) => {
            let depleted_legacy = is_account_depleted(cur_acc, threshold, monitored_models);
            if !cur_ev.eligible || cur_ev.hard_exhausted {
                (
                    true,
                    format!(
                        "hard_urgent({}->{})",
                        &cur_acc.id[..cur_acc.id.len().min(8)],
                        &best_acc.id[..best_acc.id.len().min(8)]
                    ),
                    "当前账号配额枯竭或受限".to_string(),
                )
            } else if in_urgent_cooldown {
                (false, "sticky_urgent_cooldown".to_string(), String::new())
            } else if in_manual_grace {
                (false, "sticky_manual_grace".to_string(), String::new())
            } else if cur_ev.limited_4h_only && !best_ev.limited_4h_only && !best_ev.week_low {
                (
                    true,
                    format!(
                        "upgrade_from_4h_only({}->{}[{:.2}])",
                        &cur_acc.id[..cur_acc.id.len().min(8)],
                        &best_acc.id[..best_acc.id.len().min(8)],
                        best_ev.score
                    ),
                    "自动切回完整模型 PRO 账号".to_string(),
                )
            } else if cur_ev.short_low || cur_ev.week_low || depleted_legacy {
                let strictly_healthier = (!best_ev.week_low
                    && !best_ev.short_low
                    && !best_ev.limited_4h_only)
                    || (best_ev.score > cur_ev.score + 0.15);
                if strictly_healthier {
                    let tag = if cur_ev.short_low {
                        "5hLow"
                    } else if cur_ev.week_low {
                        "weekLow"
                    } else {
                        "threshold"
                    };
                    (
                        true,
                        format!(
                            "urgent_{}({}[{:.2}]->{}[{:.2}])",
                            tag,
                            &cur_acc.id[..cur_acc.id.len().min(8)],
                            cur_ev.score,
                            &best_acc.id[..best_acc.id.len().min(8)],
                            best_ev.score
                        ),
                        format!(
                            "触发 {} 预警（周剩 {:.0}% / 5h剩 {:.0}%）",
                            tag,
                            cur_ev.gem_weekly.rem * 100.0,
                            cur_ev.gem_5h.rem * 100.0
                        ),
                    )
                } else {
                    (false, "stay_no_healthier_candidate".to_string(), String::new())
                }
            } else if !in_balance_cooldown
                && !best_ev.limited_4h_only
                && best_ev.score >= cur_ev.score * HYSTERESIS_RATIO + HYSTERESIS_DELTA
            {
                (
                    true,
                    format!(
                        "smart_pace_balance({}[score={:.2},pace={:.2}]->{}[score={:.2},pace={:.2}])",
                        &cur_acc.id[..cur_acc.id.len().min(8)],
                        cur_ev.score,
                        cur_ev.gem_weekly.pace,
                        &best_acc.id[..best_acc.id.len().min(8)],
                        best_ev.score,
                        best_ev.gem_weekly.pace
                    ),
                    format!(
                        "Magpie 智能 pace 均衡（新号周剩 {:.0}% / pace {:.2}）",
                        best_ev.gem_weekly.rem * 100.0,
                        best_ev.gem_weekly.pace
                    ),
                )
            } else {
                let tag = if in_balance_cooldown {
                    "sticky_balance_cooldown"
                } else {
                    "sticky_keep"
                };
                (
                    false,
                    format!(
                        "{}({}[{:.2}] vs {}[{:.2}])",
                        tag,
                        &cur_acc.id[..cur_acc.id.len().min(8)],
                        cur_ev.score,
                        &best_acc.id[..best_acc.id.len().min(8)],
                        best_ev.score
                    ),
                    String::new(),
                )
            }
        }
    };

    if !should_switch {
        write_smart_switch_status_snapshot(&evals, &current_classic_id, &switch_reason, threshold);
        return Ok(None);
    }

    let candidate = (*best_acc).clone();
    let current_email = current_pair
        .map(|(a, _)| a.email.clone())
        .unwrap_or_else(|| current_classic_id.clone());
    logger::log_info(&format!(
        "[SmartAutoSwitch] {} | switching {} -> {} (classic_running={}, t3_active={})",
        switch_reason, current_email, candidate.email, classic_running, t3_active
    ));

    // 7. 执行切号：经典款运行中走 classic 热切；仅用 T3 Code 时走 agy 静默写凭据 + 同步 T3 Code，不弹出桌面 IDE
    let integration_mgr = match app_handle {
        Some(h) => crate::modules::integration::SystemManager::Desktop(h.clone()),
        None => crate::modules::integration::SystemManager::Headless,
    };

    if classic_running && last_target != Some("agy") {
        account::switch_account(&candidate.id, Some("classic"), &integration_mgr).await?;
        if t3_active {
            let _ = account::set_current_account_id_with_target(&candidate.id, Some("agy"));
            let _ = account::set_current_account_id_with_target(&candidate.id, Some("classic"));
        }
    } else {
        account::switch_account(&candidate.id, Some("agy"), &integration_mgr).await?;
        let _ = account::set_current_account_id_with_target(&candidate.id, Some("classic"));
        let _ = account::set_current_account_id_with_target(&candidate.id, Some("agy"));
    }

    // 8. 更新状态与快照
    {
        let mut st = SMART_SWITCH_STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.last_switch_at = Some(Instant::now());
        st.last_seen_account_id = Some(candidate.id.clone());
        st.manual_grace_until = None;
    }
    write_smart_switch_status_snapshot(&evals, &candidate.id, &switch_reason, threshold);

    // 同步反代（如果已启动）
    for tm in proxy_state.active_token_managers().await {
        let _ = tm.reload_all_accounts().await;
    }

    // 9. 界面与系统通知提醒
    if let Some(handle) = app_handle {
        use tauri::Emitter;
        let _ = handle.emit("accounts://switched", ());
        let _ = crate::modules::tray::update_tray_menus(handle);

        let msg = format!("{}，已自动切换至 {}", notify_reason, candidate.email);
        integration_mgr.show_notification("Antigravity 智能自动切号", &msg);
    }

    Ok(Some(candidate.email))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::quota::{ModelQuota, QuotaBucket, QuotaData, QuotaGroup};
    use crate::models::{Account, TokenData};

    fn make_test_account(
        id: &str,
        email: &str,
        flash_pct: i32,
        claude_pct: i32,
        tier: Option<&str>,
    ) -> Account {
        let mut q = QuotaData::new();
        q.subscription_tier = tier.map(String::from);
        q.models.push(ModelQuota {
            name: "gemini-3.8-flash".to_string(),
            percentage: flash_pct,
            reset_time: "".to_string(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            model: None,
            supported_mime_types: None,
        });
        q.models.push(ModelQuota {
            name: "claude-sonnet-4-6".to_string(),
            percentage: claude_pct,
            reset_time: "".to_string(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            model: None,
            supported_mime_types: None,
        });

        let mut acc = Account::new(
            id.to_string(),
            email.to_string(),
            TokenData::new(
                "test_access".to_string(),
                "test_refresh".to_string(),
                3600,
                Some(email.to_string()),
                None,
                None,
                false,
                None,
            ),
        );
        acc.quota = Some(q);
        acc.last_used = 1000;
        acc
    }

    #[test]
    fn test_is_account_depleted_with_custom_threshold() {
        let acc = make_test_account("acc1", "a1@test.com", 15, 80, None);
        let monitored = vec!["gemini-3.8-flash".to_string()];

        // 阈值 20%: 15% <= 20% -> 判定为耗尽
        assert!(is_account_depleted(&acc, 20, &monitored));

        // 阈值 10%: 15% > 10% -> 未耗尽
        assert!(!is_account_depleted(&acc, 10, &monitored));
    }

    #[test]
    fn test_is_account_depleted_specific_model_trigger() {
        let acc = make_test_account("acc1", "a1@test.com", 90, 5, None);

        // 如果用户只监控 claude，5% <= 10% -> 触发耗尽
        let monitored_claude = vec!["claude".to_string()];
        assert!(is_account_depleted(&acc, 10, &monitored_claude));

        // 如果用户只监控 flash，90% > 10% -> 不触发
        let monitored_flash = vec!["gemini-3.8-flash".to_string()];
        assert!(!is_account_depleted(&acc, 10, &monitored_flash));
    }

    #[test]
    fn test_is_account_depleted_model_forbidden_only_when_all_monitored_models_frozen() {
        let mut acc = make_test_account("acc1", "a1@test.com", 90, 90, None);
        acc.forbidden_models.insert("gemini-3.8-flash".to_string());

        // 只监控被冻结的 Gemini 模型 -> 耗尽
        assert!(is_account_depleted(
            &acc,
            10,
            &["gemini-3.8-flash".to_string()]
        ));
        // 监控未被冻结的 Claude -> 不判死
        assert!(!is_account_depleted(&acc, 10, &["claude".to_string()]));
        // 同时监控两者：并非全部冻结 -> 不整号判死
        assert!(!is_account_depleted(
            &acc,
            10,
            &["gemini-3.8-flash".to_string(), "claude".to_string()]
        ));
    }

    #[test]
    fn test_find_best_candidate_satisfies_threshold() {
        let current = make_test_account("current", "cur@test.com", 5, 5, None);
        // candidate 1 has low claude (8%), so with threshold 10% it's depleted for claude
        let cand1 = make_test_account("cand1", "c1@test.com", 80, 8, Some("PRO"));
        // candidate 2 has both high (60%, 70%)
        let cand2 = make_test_account("cand2", "c2@test.com", 60, 70, Some("FREE"));

        let monitored = vec!["claude".to_string()];
        let accounts = vec![current, cand1, cand2.clone()];

        let best = find_best_candidate("current", &accounts, 10, &monitored);
        assert!(best.is_some());
        assert_eq!(best.unwrap().id, "cand2");
    }

    #[test]
    fn test_calculate_candidate_score_tier_hierarchy() {
        let monitored = vec!["claude".to_string()];
        let ultra = make_test_account("u", "u@test.com", 50, 50, Some("ULTRA"));
        let pro = make_test_account("p", "p@test.com", 50, 50, Some("PRO"));
        let enterprise = make_test_account("e", "e@test.com", 50, 50, Some("ENTERPRISE"));
        let plus = make_test_account("pl", "pl@test.com", 50, 50, Some("PLUS"));
        let free = make_test_account("f", "f@test.com", 50, 50, Some("FREE"));

        let s_ultra = calculate_candidate_score(&ultra, &monitored);
        let s_pro = calculate_candidate_score(&pro, &monitored);
        let s_ent = calculate_candidate_score(&enterprise, &monitored);
        let s_plus = calculate_candidate_score(&plus, &monitored);
        let s_free = calculate_candidate_score(&free, &monitored);

        assert!(s_ultra > s_pro);
        assert_eq!(s_pro, s_ent);
        assert!(s_pro > s_plus);
        assert!(s_plus > s_free);
    }

    #[test]
    fn test_is_account_depleted_category_gemini_and_claude() {
        let acc = make_test_account("acc1", "a1@test.com", 8, 90, None);

        // 监控 gemini (此时 flash 为 8%)，阈值 10% -> 触发耗尽
        assert!(is_account_depleted(&acc, 10, &["gemini".to_string()]));

        // 监控 claude (此时 claude 为 90%)，阈值 10% -> 未耗尽
        assert!(!is_account_depleted(&acc, 10, &["claude".to_string()]));

        // 两者都监控，任一低于阈值即触发 -> 触发耗尽
        assert!(is_account_depleted(
            &acc,
            10,
            &["gemini".to_string(), "claude".to_string()]
        ));
    }

    #[test]
    fn test_is_account_depleted_with_empty_models_quota_groups_fallback() {
        // 当 q.models 为空时，通过 q.quota_groups 回退判定
        let mut q = QuotaData::new();
        q.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: 0.05, // 5% <= 10% 耗尽阈值
                    reset_time: "".to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.80,
                    reset_time: "".to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
            ],
        }]);

        let mut acc = Account::new(
            "acc_empty_models".to_string(),
            "empty@test.com".to_string(),
            TokenData::new(
                "test_access".to_string(),
                "test_refresh".to_string(),
                3600,
                Some("empty@test.com".to_string()),
                None,
                None,
                false,
                None,
            ),
        );
        acc.quota = Some(q);

        // 默认监控空列表时使用 gemini 类别，5% <= 10% -> 耗尽
        assert!(is_account_depleted(&acc, 10, &[]));

        // 监控 gemini，5% <= 10% -> 耗尽
        assert!(is_account_depleted(&acc, 10, &["gemini".to_string()]));

        // 阈值降至 3% 时，5% > 3% -> 未耗尽
        assert!(!is_account_depleted(&acc, 3, &["gemini".to_string()]));
    }

    #[test]
    fn test_find_model_percentage_isolates_dedicated_g4_argon_and_matches_3p_bucket_id() {
        let now = chrono::Utc::now().timestamp();
        let future_reset = chrono::DateTime::from_timestamp(now + 7200, 0)
            .unwrap()
            .to_rfc3339();
        let mut q = QuotaData::new();
        q.models = vec![
            crate::models::quota::ModelQuota {
                name: "gemini-4-neon".to_string(),
                percentage: 85,
                reset_time: future_reset.clone(),
                display_name: None,
                supports_images: None,
                supports_thinking: None,
                thinking_budget: None,
                recommended: None,
                max_tokens: None,
                max_output_tokens: None,
                model: None,
                supported_mime_types: None,
            },
            crate::models::quota::ModelQuota {
                name: "claude-opus-5-5-high".to_string(),
                percentage: 70,
                reset_time: future_reset.clone(),
                display_name: None,
                supports_images: None,
                supports_thinking: None,
                thinking_budget: None,
                recommended: None,
                max_tokens: None,
                max_output_tokens: None,
                model: None,
                supported_mime_types: None,
            },
        ];
        q.quota_groups = Some(vec![
            QuotaGroup {
                display_name: "Gemini Models".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.85,
                    reset_time: future_reset.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
            QuotaGroup {
                display_name: "Gemini 4 Argon".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-argon-wtu-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.0,
                    reset_time: future_reset.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
            QuotaGroup {
                display_name: "Third Party Pool".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "3p-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.0,
                    reset_time: future_reset,
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
        ]);

        // Zeroed Argon group must NOT zero out gemini-4-neon
        assert_eq!(find_model_percentage(&q, "gemini-4-neon"), Some(85));
        // Exhausted 3p-weekly bucket (matched via bucket_id even without "claude" in display_name) MUST zero out claude
        assert_eq!(find_model_percentage(&q, "claude-opus-5-5-high"), Some(0));
    }

    #[test]
    fn test_magpie_smart_pace_week_low_and_jio_4h_only() {
        let now = chrono::Utc::now().timestamp();
        let reset_16h = chrono::DateTime::from_timestamp(now + 16 * 3600, 0)
            .unwrap()
            .to_rfc3339();
        let reset_168h = chrono::DateTime::from_timestamp(now + 168 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        // Account A: Full PRO, 67% weekly resetting in 16h -> high pace!
        let mut a = make_test_account("a_full", "a@test.com", 67, 100, Some("PRO"));
        a.quota.as_mut().unwrap().quota_groups = Some(vec![
            QuotaGroup {
                display_name: "Gemini Models".to_string(),
                description: Some("Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen".to_string()),
                buckets: vec![
                    QuotaBucket {
                        bucket_id: "gemini-weekly".to_string(),
                        window: "weekly".to_string(),
                        remaining_fraction: 0.67,
                        reset_time: reset_16h.clone(),
                        observed_at: None,
                        cycle_tokens: None,
                        display_name: None,
                        description: None,
                    },
                    QuotaBucket {
                        bucket_id: "gemini-5h".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 1.0,
                        reset_time: "".to_string(),
                        observed_at: None,
                        cycle_tokens: None,
                        display_name: None,
                        description: None,
                    },
                ],
            },
            QuotaGroup {
                display_name: "Claude and GPT models".to_string(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "3p-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 1.0,
                    reset_time: reset_168h.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                }],
            },
        ]);

        // Account B: Full PRO, 18% weekly (<= 20% weekLow) even though 5h is 98%!
        let mut b = make_test_account("b_low", "b@test.com", 18, 100, Some("PRO"));
        b.quota.as_mut().unwrap().quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: Some("Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen".to_string()),
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.18,
                    reset_time: reset_16h.clone(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: 0.98,
                    reset_time: "".to_string(),
                    observed_at: None,
                    cycle_tokens: None,
                    display_name: None,
                    description: None,
                },
            ],
        }]);

        // Account C: Jio partner promo 4H-only (100% weekly, but ONLY Gemini 4 Hydrogen)
        let mut c_q = QuotaData::new();
        c_q.subscription_tier = Some("PRO".to_string());
        c_q.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".to_string(),
            description: Some("Models within this group: Gemini 4 Hydrogen".to_string()),
            buckets: vec![QuotaBucket {
                bucket_id: "gemini-weekly".to_string(),
                window: "weekly".to_string(),
                remaining_fraction: 1.0,
                reset_time: reset_168h,
                observed_at: None,
                cycle_tokens: None,
                display_name: None,
                description: None,
            }],
        }]);
        let mut c = Account::new(
            "c_jio".to_string(),
            "c@test.com".to_string(),
            TokenData::new("t".to_string(), "r".to_string(), 3600, Some("c@test.com".to_string()), None, None, false, None),
        );
        c.quota = Some(c_q);

        // Weekly 18% with 5h 98% MUST return 18% (not 98%!) and trigger depleted at 20%
        assert_eq!(get_category_percentage(b.quota.as_ref().unwrap(), "gemini"), Some(18));
        assert!(is_account_depleted(&b, 20, &["gemini".to_string()]));

        // Smart pace evals
        let ev_a = evaluate_smart_account(&a, 20, now);
        let ev_b = evaluate_smart_account(&b, 20, now);
        let ev_c = evaluate_smart_account(&c, 20, now);

        assert!(ev_a.eligible && !ev_a.week_low && !ev_a.limited_4h_only);
        assert!(ev_b.eligible && ev_b.week_low && !ev_b.limited_4h_only);
        assert!(ev_c.eligible && ev_c.limited_4h_only);
        assert!(ev_a.score > ev_b.score);
        assert!(ev_b.score > ev_c.score);
    }
}
