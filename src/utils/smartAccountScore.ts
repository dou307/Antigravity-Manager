import type { Account, AccountTier, QuotaBucket, QuotaData } from '../types/account';
import { getAccountTier } from '../types/account';
import { isAccountAbnormal, isValidationBlockActive } from './accountStatus';
import {
    extractGemini4Codename,
    extractGroupQuotaPercentage,
    findQuotaModel,
    isDedicatedG4Group,
    isThirdPartyQuotaGroup,
} from './modelCategory';

const WEEK_SECS = 7 * 24 * 3600;
const SHORT_SECS = 5 * 3600;
const HARD_LOW_5H_FRAC = 0.12;
const HARD_EXHAUSTED_FRAC = 0.05;
const MIN_USABLE_FRAC = 0.02;

export interface SmartBucketMetrics {
    rem: number;
    pct: number;
    hoursLeft: number;
    pace: number;
    resetTime?: string;
}

export interface SmartAccountEval {
    account: Account;
    tier: AccountTier;
    isPaid: boolean;
    eligible: boolean;
    score: number;
    gemWeekly: SmartBucketMetrics;
    gem5h: SmartBucketMetrics;
    clWeekly: SmartBucketMetrics;
    cl5h: SmartBucketMetrics;
    hasClaude: boolean;
    claudeEligible: boolean;
    claudeScore: number;
    weekLow: boolean;
    shortLow: boolean;
    claudeWeekLow: boolean;
    claudeShortLow: boolean;
    hardExhausted: boolean;
    limited4hOnly: boolean;
}

export interface BestAccountsSelection {
    overallBest?: SmartAccountEval;
    bestGemini?: SmartAccountEval;
    bestClaude?: SmartAccountEval;
    isCurrentAlreadyBest: boolean;
}

/**
 * 判定账号是否为合作伙伴促销限权号（例如 Jio Google One 仅开放 Gemini 4 Hydrogen，无 Neon/Claude）
 * 与 Rust 后端 `auto_switch::is_limited_4h_only` 保持严格一致。
 */
export function isLimited4hOnly(quota?: QuotaData | null): boolean {
    if (!quota) return false;

    let hasFullEntitlement = false;
    let explicitlyHydrogenOnly = false;

    for (const g of quota.quota_groups || []) {
        const dname = (g.display_name || '').toLowerCase();
        const desc = (g.description || '').toLowerCase();
        if (
            dname.includes('claude') ||
            dname.includes('3p') ||
            desc.includes('neon') ||
            desc.includes('claude')
        ) {
            hasFullEntitlement = true;
        }
        if (desc.includes('hydrogen') && !desc.includes('neon') && !desc.includes('carbon')) {
            explicitlyHydrogenOnly = true;
        }
    }

    if (!hasFullEntitlement) {
        for (const m of quota.models || []) {
            const nl = (m?.name || '').toLowerCase();
            if (nl.includes('gemini-4-neon') || nl.includes('claude-')) {
                hasFullEntitlement = true;
                break;
            }
        }
    }

    if (hasFullEntitlement) {
        return false;
    }

    return (
        explicitlyHydrogenOnly ||
        (quota.models || []).some(m => (m?.name || '').toLowerCase().includes('gemini-4-hydrogen'))
    );
}

function parseBucketMetrics(
    bucket: QuotaBucket | undefined,
    windowSecs: number,
    nowSecs: number,
    defaultRem: number
): SmartBucketMetrics {
    if (!bucket) {
        const clamped = Math.max(0, Math.min(1, defaultRem));
        return {
            rem: clamped,
            pct: Math.round(clamped * 100),
            hoursLeft: windowSecs / 3600,
            pace: clamped,
        };
    }

    const rem = Math.max(0, Math.min(1, bucket.remaining_fraction));
    const trimmed = (bucket.reset_time || '').trim();
    let timeLeft = windowSecs;

    if (trimmed) {
        const parsedMs = Date.parse(trimmed);
        if (!Number.isNaN(parsedMs)) {
            const diff = parsedMs / 1000 - nowSecs;
            if (diff <= 0) {
                timeLeft = windowSecs;
            } else {
                timeLeft = Math.max(60, Math.min(windowSecs, diff));
            }
        }
    }

    const timeFrac = timeLeft / windowSecs;
    const minTimeFrac = windowSecs >= WEEK_SECS ? 0.03 : 0.05;
    const pace = rem / Math.max(timeFrac, minTimeFrac);

    return {
        rem,
        pct: Math.round(rem * 100),
        hoursLeft: timeLeft / 3600,
        pace,
        resetTime: trimmed || undefined,
    };
}

function getTierMultiplier(tier: AccountTier): number {
    switch (tier) {
        case 'ultra':
            return 1.35;
        case 'pro':
        case 'enterprise':
            return 1.0;
        case 'plus':
            return 0.85;
        default:
            return 0.6;
    }
}

function getFallbackCategoryFrac(quota: QuotaData, category: 'gemini' | 'claude'): number {
    const weekly = extractGroupQuotaPercentage(quota, category, 'weekly');
    const fiveHour = extractGroupQuotaPercentage(quota, category, '5h');
    if (weekly !== null && fiveHour !== null) {
        return Math.min(weekly <= 5 ? 0 : weekly, fiveHour) / 100;
    }
    if (weekly !== null) {
        return (weekly <= 5 ? 0 : weekly) / 100;
    }
    if (fiveHour !== null) {
        return fiveHour / 100;
    }

    if (category === 'gemini') {
        const pro = findQuotaModel(quota.models, 'gemini-pro')?.percentage;
        if (typeof pro === 'number') return pro / 100;
        const flash = findQuotaModel(quota.models, 'gemini-flash')?.percentage;
        if (typeof flash === 'number') return flash / 100;
        const anyGem = quota.models?.find(m => (m?.name || '').toLowerCase().includes('gemini'))?.percentage;
        if (typeof anyGem === 'number') return anyGem / 100;
    } else {
        const cl = findQuotaModel(quota.models, 'claude')?.percentage;
        if (typeof cl === 'number') return cl / 100;
        const any3p = quota.models?.find(m => {
            const n = (m?.name || '').toLowerCase();
            return n.includes('claude') || n.includes('gpt');
        })?.percentage;
        if (typeof any3p === 'number') return any3p / 100;
    }

    return 0;
}

/**
 * 仿 Magpie `routing=smart` 策略计算单个账号的 Gemini 综合评分与 Claude 评分，
 * 与 Rust 后端 `auto_switch::evaluate_smart_account` 保持口径一致。
 */
export function evaluateSmartAccount(
    account: Account,
    thresholdPct: number = 20,
    nowSecs: number = Math.floor(Date.now() / 1000)
): SmartAccountEval {
    const tier = getAccountTier(account);
    const isPaid = tier === 'ultra' || tier === 'pro' || tier === 'plus' || tier === 'enterprise';
    const zeroWeek: SmartBucketMetrics = { rem: 0, pct: 0, hoursLeft: WEEK_SECS / 3600, pace: 0 };
    const full5h: SmartBucketMetrics = { rem: 1, pct: 100, hoursLeft: SHORT_SECS / 3600, pace: 1 };

    const makeIneligible = (
        overrides: Partial<SmartAccountEval> = {}
    ): SmartAccountEval => ({
        account,
        tier,
        isPaid,
        eligible: false,
        score: -1,
        gemWeekly: zeroWeek,
        gem5h: full5h,
        clWeekly: zeroWeek,
        cl5h: zeroWeek,
        hasClaude: false,
        claudeEligible: false,
        claudeScore: -1,
        weekLow: true,
        shortLow: false,
        claudeWeekLow: true,
        claudeShortLow: false,
        hardExhausted: true,
        limited4hOnly: false,
        ...overrides,
    });

    if (account.disabled || account.banned || isValidationBlockActive(account, nowSecs) || isAccountAbnormal(account)) {
        return makeIneligible();
    }

    const q = account.quota;
    if (!q) {
        return makeIneligible({ weekLow: false, claudeWeekLow: false, hardExhausted: false });
    }
    if (q.is_forbidden) {
        return makeIneligible();
    }

    let gemWeeklyBucket: QuotaBucket | undefined;
    let gem5hBucket: QuotaBucket | undefined;
    let clWeeklyBucket: QuotaBucket | undefined;
    let cl5hBucket: QuotaBucket | undefined;
    let hasThirdPartyGroup = false;

    if (q.quota_groups && q.quota_groups.length > 0) {
        const knownCodenames = (q.models || [])
            .map(m => extractGemini4Codename(m.name || ''))
            .filter((c): c is string => Boolean(c));

        for (const g of q.quota_groups) {
            if (isDedicatedG4Group(g, knownCodenames)) continue;
            const is3p = isThirdPartyQuotaGroup(g);
            if (is3p && (g.buckets?.length || 0) > 0) {
                hasThirdPartyGroup = true;
            }
            for (const b of g.buckets || []) {
                const win = `${b.window || ''} ${b.bucket_id || ''}`.toLowerCase();
                const isWeek = win.includes('week') || win.includes('7d');
                const is5h = win.includes('5h') || win.includes('hour');
                if (!is3p) {
                    if (isWeek && !gemWeeklyBucket) gemWeeklyBucket = b;
                    else if (is5h && !gem5hBucket) gem5hBucket = b;
                } else {
                    if (isWeek && !clWeeklyBucket) clWeeklyBucket = b;
                    else if (is5h && !cl5hBucket) cl5hBucket = b;
                }
            }
        }
    }

    const fallbackGemRem = getFallbackCategoryFrac(q, 'gemini');
    const fallbackClRem = getFallbackCategoryFrac(q, 'claude');

    const gemWeekly = parseBucketMetrics(gemWeeklyBucket, WEEK_SECS, nowSecs, fallbackGemRem);
    const gem5h = parseBucketMetrics(gem5hBucket, SHORT_SECS, nowSecs, 1.0);
    const clWeekly = parseBucketMetrics(clWeeklyBucket, WEEK_SECS, nowSecs, fallbackClRem);
    const cl5h = parseBucketMetrics(cl5hBucket, SHORT_SECS, nowSecs, clWeeklyBucket ? 1.0 : fallbackClRem);

    const limited4hOnly = isLimited4hOnly(q);
    const hasClaudeModel = (q.models || []).some(m => {
        const n = (m?.name || '').toLowerCase();
        return (
            !n.includes('-disabled') &&
            !n.endsWith('_disabled') &&
            !(m as any)?.disabled &&
            (n.startsWith('claude') || n.startsWith('gpt'))
        );
    });
    const hasClaude = !limited4hOnly && (hasThirdPartyGroup || hasClaudeModel);

    const clampedThreshold = Math.max(5, Math.min(50, thresholdPct));
    const weekLowFrac = clampedThreshold / 100;
    const softWeekLowFrac = Math.min(weekLowFrac + 0.1, 0.4);
    const tierMult = getTierMultiplier(tier);

    // 1. Gemini 综合评分（与 Rust auto_switch::evaluate_smart_account 对齐）
    const geminiForbidden = Boolean(
        account.forbidden_models?.some(m => m.toLowerCase().includes('gemini'))
    );
    const gemEff = Math.min(gemWeekly.rem, gem5h.rem);
    const weekLow =
        gemWeekly.rem <= weekLowFrac || (gemWeekly.rem <= softWeekLowFrac && gemWeekly.pace < 0.75);
    const shortLow = gem5h.rem <= HARD_LOW_5H_FRAC;
    const hardExhausted = gemEff <= HARD_EXHAUSTED_FRAC;

    let eligible = !geminiForbidden && gemEff > MIN_USABLE_FRAC;
    let score = -1;
    if (eligible) {
        if (limited4hOnly) {
            score = 0.05 + Math.min(gemWeekly.pace, 3.0) * 0.03;
        } else if (shortLow) {
            score = gem5h.rem * 0.25;
        } else if (weekLow) {
            score = Math.min(gemWeekly.pace, 1.0) * 0.45 + gemWeekly.rem * 0.25;
        } else {
            const wTerm = Math.min(gemWeekly.pace, 6.0) * 0.7;
            const sTerm = Math.min(gem5h.pace, 3.0) * 0.15;
            const cTerm = clWeekly.rem > 0.05 ? Math.min(clWeekly.pace, 4.0) * 0.15 : 0;
            score = (wTerm + sTerm + cTerm) * tierMult;
        }
    }

    // 2. Claude 独立 Magpie Pace 评分
    const claudeForbidden = Boolean(
        account.forbidden_models?.some(m => {
            const l = m.toLowerCase();
            return l.includes('claude') || l.includes('gpt');
        })
    );
    const clEff = Math.min(clWeekly.rem, cl5h.rem);
    const claudeWeekLow =
        clWeekly.rem <= weekLowFrac || (clWeekly.rem <= softWeekLowFrac && clWeekly.pace < 0.75);
    const claudeShortLow = cl5h.rem <= HARD_LOW_5H_FRAC;
    const claudeEligible = hasClaude && !claudeForbidden && clEff > MIN_USABLE_FRAC;

    let claudeScore = -1;
    if (claudeEligible) {
        if (claudeShortLow) {
            claudeScore = cl5h.rem * 0.25;
        } else if (claudeWeekLow) {
            claudeScore = Math.min(clWeekly.pace, 1.0) * 0.45 + clWeekly.rem * 0.25;
        } else {
            const wTerm = Math.min(clWeekly.pace, 6.0) * 0.75;
            const sTerm = Math.min(cl5h.pace, 3.0) * 0.25;
            claudeScore = (wTerm + sTerm) * tierMult;
        }
    }

    return {
        account,
        tier,
        isPaid,
        eligible,
        score,
        gemWeekly,
        gem5h,
        clWeekly,
        cl5h,
        hasClaude,
        claudeEligible,
        claudeScore,
        weekLow,
        shortLow,
        claudeWeekLow,
        claudeShortLow,
        hardExhausted,
        limited4hOnly,
    };
}

/**
 * 为 Dashboard「最佳账号推荐」卡片挑选推荐账号：
 * - 不再人为隐藏当前最优号（避免当前已是最优号时，点一键切换反被降级到残血号）
 * - 使用与 Rust 后端完全一致的 Magpie `pace` + `weekLow` + `5hLow` + `Jio 4H 降权` 排序
 */
export function pickBestAccountsForDashboard(
    accounts: Account[],
    currentTargetAccountId?: string | null,
    thresholdPct: number = 20,
    nowSecs: number = Math.floor(Date.now() / 1000)
): BestAccountsSelection {
    const evals = accounts.map(acc => evaluateSmartAccount(acc, thresholdPct, nowSecs));

    const geminiSorted = evals
        .filter(ev => ev.eligible)
        .sort((a, b) => {
            if (b.score !== a.score) return b.score - a.score;
            return b.gemWeekly.rem - a.gemWeekly.rem;
        });

    const claudeSorted = evals
        .filter(ev => ev.claudeEligible)
        .sort((a, b) => {
            if (b.claudeScore !== a.claudeScore) return b.claudeScore - a.claudeScore;
            return b.clWeekly.rem - a.clWeekly.rem;
        });

    const overallBest = geminiSorted[0] ?? claudeSorted[0];
    let bestGemini = geminiSorted[0];
    let bestClaude = claudeSorted[0];

    // 若 Gemini 与 Claude 最佳指向同一账号，优先保留 Gemini #1，并为 Claude 槽位挑选健康备用号（方便手动备选）
    if (bestGemini && bestClaude && bestGemini.account.id === bestClaude.account.id) {
        const nextClaude = claudeSorted[1];
        const nextGemini = geminiSorted[1];

        const nextClaudeHealthy = Boolean(
            nextClaude && !nextClaude.claudeWeekLow && !nextClaude.claudeShortLow
        );
        const nextGeminiHealthy = Boolean(
            nextGemini && !nextGemini.weekLow && !nextGemini.shortLow && !nextGemini.limited4hOnly
        );

        if (nextClaudeHealthy) {
            bestClaude = nextClaude;
        } else if (nextGeminiHealthy && bestGemini.account.id !== currentTargetAccountId) {
            bestGemini = nextGemini;
        } else if (nextClaude) {
            bestClaude = nextClaude;
        }
    }

    const isCurrentAlreadyBest = Boolean(
        overallBest && currentTargetAccountId && overallBest.account.id === currentTargetAccountId
    );

    return {
        overallBest,
        bestGemini,
        bestClaude,
        isCurrentAlreadyBest,
    };
}
