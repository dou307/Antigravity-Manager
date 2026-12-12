/**
 * Unit tests for Magpie-style pace smart account scoring (frontend parity with Rust auto_switch.rs).
 * Run: npx tsx src/utils/__tests__/smartAccountScore.test.ts
 */
import type { Account } from '../../types/account';
import {
    evaluateSmartAccount,
    isLimited4hOnly,
    pickBestAccountsForDashboard,
} from '../smartAccountScore';

function assert(cond: unknown, msg: string): void {
    if (!cond) {
        throw new Error(`Assertion failed: ${msg}`);
    }
}

function assertEqual<T>(actual: T, expected: T, label: string): void {
    if (actual !== expected) {
        throw new Error(`${label}: expected ${String(expected)}, got ${String(actual)}`);
    }
}

const NOW = Math.floor(Date.parse('2026-12-12T09:52:00Z') / 1000);

function makeAccount(opts: {
    id: string;
    email: string;
    tier?: string;
    gemWeeklyFrac?: number;
    gemWeeklyReset?: string;
    gem5hFrac?: number;
    gem5hReset?: string;
    clWeeklyFrac?: number;
    clWeeklyReset?: string;
    cl5hFrac?: number;
    cl5hReset?: string;
    jio4hOnly?: boolean;
    forbidden?: boolean;
}): Account {
    const groups = [];
    if (opts.gemWeeklyFrac !== undefined) {
        groups.push({
            display_name: 'Gemini Models',
            description: opts.jio4hOnly
                ? 'Models within this group: Gemini 4 Hydrogen'
                : 'Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen',
            buckets: [
                {
                    bucket_id: 'gemini-weekly',
                    window: 'weekly',
                    remaining_fraction: opts.gemWeeklyFrac,
                    reset_time: opts.gemWeeklyReset || '2026-12-19T09:52:00Z',
                },
                ...(opts.gem5hFrac !== undefined
                    ? [
                          {
                              bucket_id: 'gemini-5h',
                              window: '5h',
                              remaining_fraction: opts.gem5hFrac,
                              reset_time: opts.gem5hReset || '2026-12-12T14:52:00Z',
                          },
                      ]
                    : []),
            ],
        });
    }
    if (!opts.jio4hOnly && opts.clWeeklyFrac !== undefined) {
        groups.push({
            display_name: 'Claude and GPT models',
            description: 'Models within this group: Claude Opus 5.5, Claude Sonnet 5.5',
            buckets: [
                {
                    bucket_id: '3p-weekly',
                    window: 'weekly',
                    remaining_fraction: opts.clWeeklyFrac,
                    reset_time: opts.clWeeklyReset || '2026-12-19T09:52:00Z',
                },
                {
                    bucket_id: '3p-5h',
                    window: '5h',
                    remaining_fraction: opts.cl5hFrac ?? 1.0,
                    reset_time: opts.cl5hReset || '2026-12-12T14:52:00Z',
                },
            ],
        });
    }

    return {
        id: opts.id,
        email: opts.email,
        token: {
            access_token: 'tok',
            refresh_token: 'ref',
            expires_in: 3600,
            expiry_timestamp: NOW + 3600,
            token_type: 'Bearer',
        },
        quota: {
            subscription_tier: opts.tier ?? 'PRO',
            is_forbidden: opts.forbidden ?? false,
            last_updated: NOW,
            models: opts.jio4hOnly
                ? [
                      { name: 'gemini-4-hydrogen-high', percentage: 100, reset_time: '' },
                      { name: 'gemini-4-carbon-high', percentage: 100, reset_time: '' },
                  ]
                : [
                      { name: 'gemini-4-neon-high', percentage: 100, reset_time: '' },
                      { name: 'claude-opus-5-5-high', percentage: 100, reset_time: '' },
                  ],
            quota_groups: groups,
        },
        created_at: NOW - 86400,
        last_used: NOW - 60,
    };
}

// 1. Real pool snapshot test: weekly-low 8% account must NEVER beat healthy PRO accounts even if 5h=100%
const picek = makeAccount({
    id: 'fec23426',
    email: 'picek3302@gmail.com',
    gemWeeklyFrac: 0.647,
    gemWeeklyReset: '2026-12-13T00:43:59Z', // ~14.9h left -> high pace
    gem5hFrac: 0.952,
    clWeeklyFrac: 1.0,
    clWeeklyReset: '2026-12-12T14:12:01Z', // ~4.3h left -> highest Claude pace
});

const bewo = makeAccount({
    id: 'fc6e239f',
    email: 'bewojonas45@gmail.com',
    gemWeeklyFrac: 0.245,
    gemWeeklyReset: '2026-12-13T02:47:02Z',
    gem5hFrac: 0.782,
    clWeeklyFrac: 1.0,
    clWeeklyReset: '2026-12-17T05:29:05Z',
});

const dangLow = makeAccount({
    id: 'fdaaee44',
    email: 'dangvankhoi90@gmail.com',
    gemWeeklyFrac: 0.08,
    gemWeeklyReset: '2026-12-12T21:54:18Z',
    gem5hFrac: 1.0, // Previously tricked BestAccounts into showing 100%!
    clWeeklyFrac: 1.0,
    clWeeklyReset: '2026-12-19T05:10:01Z',
});

const jio4h = makeAccount({
    id: '57349f61',
    email: 'colsantcourtney@gmail.com',
    gemWeeklyFrac: 1.0,
    gem5hFrac: 1.0,
    jio4hOnly: true,
});

const freeForbidden = makeAccount({
    id: 'c23858d4',
    email: 'yuhaodou912@gmail.com',
    tier: 'FREE',
    gemWeeklyFrac: 1.0,
    forbidden: true,
});

const pool = [dangLow, jio4h, freeForbidden, bewo, picek];

assert(isLimited4hOnly(jio4h.quota), 'Jio 4H account must be detected as limited4hOnly');
assert(!isLimited4hOnly(picek.quota), 'Full PRO account must not be flagged limited4hOnly');

const evPicek = evaluateSmartAccount(picek, 20, NOW);
const evBewo = evaluateSmartAccount(bewo, 20, NOW);
const evDang = evaluateSmartAccount(dangLow, 20, NOW);
const evJio = evaluateSmartAccount(jio4h, 20, NOW);
const evFree = evaluateSmartAccount(freeForbidden, 20, NOW);

assert(evPicek.score > evBewo.score, 'picek (65% wk, high pace) must beat bewo (25% wk)');
assert(evBewo.score > evDang.score, 'bewo (25% wk healthy) must beat dang (8% weekLow)');
assert(evDang.weekLow, 'dang (8% wk) must be marked weekLow');
assert(evDang.score > evJio.score, 'even weekLow full PRO must beat Jio 4H-only');
assert(!evJio.claudeEligible, 'Jio 4H-only must not be Claude-eligible');
assert(!evFree.eligible, 'forbidden FREE account must be ineligible');

// When picek is already active, overallBest must STILL be picek (isCurrentAlreadyBest = true)
const selWhenOnBest = pickBestAccountsForDashboard(pool, picek.id, 20, NOW);
assertEqual(selWhenOnBest.overallBest?.account.id, picek.id, 'overallBest when on picek');
assertEqual(selWhenOnBest.isCurrentAlreadyBest, true, 'isCurrentAlreadyBest when on picek');
assertEqual(selWhenOnBest.bestGemini?.account.id, picek.id, 'bestGemini should show true #1 picek');
assertEqual(selWhenOnBest.bestClaude?.account.id, bewo.id, 'bestClaude should pick distinct healthy backup bewo');

// When currently on dangLow (8%), overallBest must recommend switching to picek
const selWhenOnLow = pickBestAccountsForDashboard(pool, dangLow.id, 20, NOW);
assertEqual(selWhenOnLow.overallBest?.account.id, picek.id, 'overallBest when on dangLow');
assertEqual(selWhenOnLow.isCurrentAlreadyBest, false, 'isCurrentAlreadyBest when on dangLow');

// 2. Pace priority: account resetting soon (use-it-or-lose-it) beats higher raw weekly resetting far away
const expiringSoon = makeAccount({
    id: 'soon',
    email: 'soon@test.com',
    gemWeeklyFrac: 0.4,
    gemWeeklyReset: '2026-12-12T20:00:00Z', // ~10h left
    gem5hFrac: 0.9,
    clWeeklyFrac: 0.5,
});
const freshWeek = makeAccount({
    id: 'fresh',
    email: 'fresh@test.com',
    gemWeeklyFrac: 0.55,
    gemWeeklyReset: '2026-12-18T20:00:00Z', // ~6.4d left
    gem5hFrac: 0.9,
    clWeeklyFrac: 0.5,
});
const selPace = pickBestAccountsForDashboard([freshWeek, expiringSoon], undefined, 20, NOW);
assertEqual(selPace.overallBest?.account.id, 'soon', 'Magpie pace should prioritize soon-to-reset surplus account');

// 3. Jio 4H fallback: only picked when all full PRO accounts are exhausted
const exhaustedPro = makeAccount({
    id: 'empty-pro',
    email: 'empty@test.com',
    gemWeeklyFrac: 0.01,
    gem5hFrac: 1.0,
    clWeeklyFrac: 0.0,
});
const selFallback = pickBestAccountsForDashboard([exhaustedPro, jio4h], undefined, 20, NOW);
assertEqual(selFallback.overallBest?.account.id, jio4h.id, 'Jio 4H should serve as fallback when full PRO exhausted');

console.log('smartAccountScore tests passed');
