import { useState, useMemo } from 'react';
import { TrendingUp, ArrowRightLeft, Zap, Laptop, Code2, Terminal, Blocks, Tag, Check } from 'lucide-react';
import { Account, ActiveClientsStatus } from '../../types/account';
import { useTranslation } from 'react-i18next';
import { ClientTarget } from '../../utils/dashboardGreeting';
import { parseTags } from '../../utils/tagUtils';
import { pickBestAccountsForDashboard, SmartAccountEval } from '../../utils/smartAccountScore';

interface BestAccountsProps {
    accounts: Account[];
    currentAccountId?: string;
    activeClients?: ActiveClientsStatus;
    selectedClient?: ClientTarget;
    onSelectClient?: (client: ClientTarget) => void;
    onSwitch?: (accountId: string, targetIde?: string) => void;
    thresholdPct?: number;
}

type TargetIdeType = ClientTarget;

function formatResetCountdown(hoursLeft: number): string {
    if (!Number.isFinite(hoursLeft) || hoursLeft <= 0) return '';
    if (hoursLeft < 1) {
        return `${Math.max(1, Math.round(hoursLeft * 60))}m`;
    }
    if (hoursLeft < 24) {
        return `${hoursLeft.toFixed(1)}h`;
    }
    return `${(hoursLeft / 24).toFixed(1)}d`;
}

function BestAccounts({
    accounts,
    currentAccountId,
    activeClients,
    selectedClient,
    onSelectClient,
    onSwitch,
    thresholdPct = 20,
}: BestAccountsProps) {
    const { t } = useTranslation();
    const [internalTargetIde, setInternalTargetIde] = useState<TargetIdeType>('agy');
    const targetIde = selectedClient ?? internalTargetIde;
    const handleSelectTarget = (next: TargetIdeType) => {
        if (onSelectClient) {
            onSelectClient(next);
        } else {
            setInternalTargetIde(next);
        }
    };

    const clientTargets = [
        {
            key: 'classic' as TargetIdeType,
            label: t('accounts.client_classic', '经典款'),
            icon: Laptop,
            activeBg: 'bg-blue-600 text-white shadow-xs',
        },
        {
            key: 'ide' as TargetIdeType,
            label: t('accounts.client_ide', 'IDE'),
            icon: Code2,
            activeBg: 'bg-sky-600 text-white shadow-xs',
        },
        {
            key: 'agy' as TargetIdeType,
            label: t('accounts.client_cli', 'CLI'),
            icon: Terminal,
            activeBg: 'bg-emerald-600 text-white shadow-xs',
        },
        {
            key: 'acp' as TargetIdeType,
            label: t('accounts.client_acp', 'Plugin'),
            icon: Blocks,
            activeBg: 'bg-violet-600 text-white shadow-xs',
        },
    ];

    // 获取当前所选目标客户端当前已生效的账号 ID
    const currentTargetAccountId = useMemo(() => {
        switch (targetIde) {
            case 'classic':
                return activeClients?.classic_account_id || currentAccountId;
            case 'ide':
                return activeClients?.ide_account_id;
            case 'agy':
                return activeClients?.agy_account_id;
            case 'acp':
                return activeClients?.acp_account_id;
        }
    }, [targetIde, activeClients, currentAccountId]);

    // 使用与 Rust 后端完全一致的 Magpie Pace + 周额度 + Jio 4H 降权评分挑选最佳账号
    const { overallBest, bestGemini, bestClaude, isCurrentAlreadyBest } = useMemo(
        () => pickBestAccountsForDashboard(accounts, currentTargetAccountId, thresholdPct),
        [accounts, currentTargetAccountId, thresholdPct]
    );

    const currentTargetName =
        clientTargets.find(item => item.key === targetIde)?.label || t('accounts.client_cli', 'CLI');

    const renderAccountTags = (customLabel?: string) => {
        const tags = parseTags(customLabel);
        if (tags.length === 0) return null;
        return (
            <div className="flex items-center gap-1 flex-wrap mt-1">
                {tags.slice(0, 2).map((tag, idx) => (
                    <span
                        key={`${tag}-${idx}`}
                        className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-md bg-orange-100 dark:bg-orange-900/35 text-orange-700 dark:text-orange-300 text-[10px] font-bold border border-orange-200/50 dark:border-orange-800/40"
                    >
                        <Tag className="w-2.5 h-2.5" aria-hidden="true" />
                        {tag}
                    </span>
                ))}
                {tags.length > 2 && (
                    <span
                        className="px-1.5 py-0.5 rounded-md bg-gray-100 dark:bg-base-200 text-gray-500 dark:text-gray-400 text-[10px] font-bold border border-gray-200 dark:border-base-300"
                        title={tags.slice(2).join(', ')}
                    >
                        +{tags.length - 2}
                    </span>
                )}
            </div>
        );
    };

    const renderStatusBadges = (ev: SmartAccountEval, category: 'gemini' | 'claude') => {
        const isCurrent = Boolean(currentTargetAccountId && ev.account.id === currentTargetAccountId);
        const isWeekLow = category === 'gemini' ? ev.weekLow : ev.claudeWeekLow;
        const isShortLow = category === 'gemini' ? ev.shortLow : ev.claudeShortLow;
        return (
            <span className="inline-flex items-center gap-1 ml-1.5">
                {isCurrent && (
                    <span className="px-1.5 py-0.2 rounded bg-emerald-600/15 dark:bg-emerald-400/20 text-emerald-700 dark:text-emerald-300 text-[10px] font-bold">
                        {t('dashboard.current_active_badge', '当前')}
                    </span>
                )}
                {ev.limited4hOnly && (
                    <span className="px-1.5 py-0.2 rounded bg-amber-500/15 text-amber-700 dark:text-amber-300 text-[10px] font-bold">
                        {t('dashboard.limited_4h_badge', '仅4H')}
                    </span>
                )}
                {!ev.limited4hOnly && isWeekLow && (
                    <span className="px-1.5 py-0.2 rounded bg-amber-500/15 text-amber-700 dark:text-amber-300 text-[10px] font-bold">
                        {t('dashboard.week_low_badge', '周低')}
                    </span>
                )}
                {!ev.limited4hOnly && !isWeekLow && isShortLow && (
                    <span className="px-1.5 py-0.2 rounded bg-amber-500/15 text-amber-700 dark:text-amber-300 text-[10px] font-bold">
                        {t('dashboard.short_low_badge', '5h低')}
                    </span>
                )}
            </span>
        );
    };

    const isGeminiCurrent = Boolean(
        bestGemini && currentTargetAccountId && bestGemini.account.id === currentTargetAccountId
    );
    const isClaudeCurrent = Boolean(
        bestClaude && currentTargetAccountId && bestClaude.account.id === currentTargetAccountId
    );

    const weeklyPrefix = t('dashboard.mini_view_weekly_short', '周');

    return (
        <div className="bg-white dark:bg-[#15161b] rounded-2xl p-5 shadow-sm dark:shadow-xl dark:shadow-black/40 border border-gray-100 dark:border-white/[0.10] h-full flex flex-col hover:shadow-md transition-shadow">
            {/* 标题栏与目标应用选择器 */}
            <div className="flex items-center justify-between mb-3 gap-2 flex-wrap">
                <h2 className="text-base font-semibold text-gray-900 dark:text-base-content flex items-center gap-2">
                    <TrendingUp className="w-4 h-4 text-blue-500 dark:text-blue-400" />
                    {t('dashboard.best_accounts', '最佳账号推荐')}
                </h2>

                {/* 目标客户端药丸选择器 */}
                <div className="flex items-center bg-gray-100 dark:bg-base-200/90 p-1 rounded-xl border border-gray-200/70 dark:border-white/10 gap-1">
                    {clientTargets.map(target => {
                        const Icon = target.icon;
                        const isSelected = targetIde === target.key;
                        return (
                            <button
                                key={target.key}
                                type="button"
                                aria-pressed={isSelected}
                                onClick={() => handleSelectTarget(target.key)}
                                className={`flex items-center gap-1 px-2.5 py-1 rounded-lg text-xs font-semibold transition-all cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 ${
                                    isSelected
                                        ? target.activeBg
                                        : 'text-gray-600 dark:text-gray-400 hover:text-gray-900 dark:hover:text-white hover:bg-gray-200/60 dark:hover:bg-white/5'
                                }`}
                            >
                                <Icon className="w-3.5 h-3.5" aria-hidden="true" />
                                <span>{target.label}</span>
                            </button>
                        );
                    })}
                </div>
            </div>

            <div className="space-y-2 flex-1">
                {/* Gemini 最佳（Magpie Pace 综合优先） */}
                {bestGemini && (
                    <div className="flex items-center justify-between p-2.5 bg-green-50 dark:bg-emerald-500/[0.08] rounded-xl border border-green-100 dark:border-emerald-500/30">
                        <div className="flex-1 min-w-0">
                            <div className="text-[11px] text-emerald-800 dark:text-emerald-300 font-semibold mb-0.5 flex items-center flex-wrap">
                                <span>{t('dashboard.for_gemini')}</span>
                                {renderStatusBadges(bestGemini, 'gemini')}
                            </div>
                            <div
                                className="font-medium text-sm text-gray-900 dark:text-zinc-100 truncate"
                                title={bestGemini.account.email}
                            >
                                {bestGemini.account.email}
                            </div>
                            <div className="text-[11px] text-gray-500 dark:text-zinc-400 font-mono tabular-nums mt-0.5 truncate">
                                {`5h ${bestGemini.gem5h.pct}% · pace ${bestGemini.gemWeekly.pace.toFixed(1)}${
                                    formatResetCountdown(bestGemini.gemWeekly.hoursLeft)
                                        ? ` · ${formatResetCountdown(bestGemini.gemWeekly.hoursLeft)}`
                                        : ''
                                }`}
                            </div>
                            {renderAccountTags(bestGemini.account.custom_label)}
                        </div>
                        <div className="ml-2 flex items-center gap-2 shrink-0">
                            <div
                                className={`px-2.5 py-0.5 text-xs font-bold font-mono tabular-nums rounded-full shadow-xs border ${
                                    bestGemini.weekLow || bestGemini.limited4hOnly
                                        ? 'bg-amber-100 text-amber-800 border-amber-200 dark:bg-amber-500/20 dark:text-amber-300 dark:border-amber-500/40'
                                        : 'bg-emerald-100 text-emerald-800 border-emerald-200 dark:bg-emerald-500/20 dark:text-emerald-300 dark:border-emerald-500/40'
                                }`}
                                title={`Weekly ${bestGemini.gemWeekly.pct}% | 5h ${bestGemini.gem5h.pct}% | Pace ${bestGemini.gemWeekly.pace.toFixed(2)} | Score ${bestGemini.score.toFixed(2)}`}
                            >
                                {`${weeklyPrefix} ${bestGemini.gemWeekly.pct}%`}
                            </div>
                            {onSwitch &&
                                (isGeminiCurrent ? (
                                    <span
                                        className="p-1.5 rounded-lg text-emerald-600 dark:text-emerald-400"
                                        title={t('dashboard.already_active_on_target', {
                                            target: currentTargetName,
                                            defaultValue: `当前已生效于 ${currentTargetName}`,
                                        })}
                                    >
                                        <Check className="w-3.5 h-3.5" aria-hidden="true" />
                                    </span>
                                ) : (
                                    <button
                                        type="button"
                                        onClick={() => onSwitch(bestGemini.account.id, targetIde)}
                                        className="p-1.5 rounded-lg text-gray-600 dark:text-gray-300 hover:text-blue-600 dark:hover:text-blue-400 hover:bg-white/80 dark:hover:bg-white/10 transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                                        aria-label={t('dashboard.switch_this_to_target', {
                                            target: currentTargetName,
                                        })}
                                        title={t('dashboard.switch_this_to_target', {
                                            target: currentTargetName,
                                        })}
                                    >
                                        <ArrowRightLeft className="w-3.5 h-3.5" aria-hidden="true" />
                                    </button>
                                ))}
                        </div>
                    </div>
                )}

                {/* Claude 最佳（Magpie Pace 独立评估） */}
                {bestClaude && (
                    <div className="flex items-center justify-between p-2.5 bg-cyan-50 dark:bg-cyan-500/[0.08] rounded-xl border border-cyan-100 dark:border-cyan-500/30">
                        <div className="flex-1 min-w-0">
                            <div className="text-[11px] text-cyan-800 dark:text-cyan-300 font-semibold mb-0.5 flex items-center flex-wrap">
                                <span>{t('dashboard.for_claude')}</span>
                                {renderStatusBadges(bestClaude, 'claude')}
                            </div>
                            <div
                                className="font-medium text-sm text-gray-900 dark:text-zinc-100 truncate"
                                title={bestClaude.account.email}
                            >
                                {bestClaude.account.email}
                            </div>
                            <div className="text-[11px] text-gray-500 dark:text-zinc-400 font-mono tabular-nums mt-0.5 truncate">
                                {`5h ${bestClaude.cl5h.pct}% · pace ${bestClaude.clWeekly.pace.toFixed(1)}${
                                    formatResetCountdown(bestClaude.clWeekly.hoursLeft)
                                        ? ` · ${formatResetCountdown(bestClaude.clWeekly.hoursLeft)}`
                                        : ''
                                }`}
                            </div>
                            {renderAccountTags(bestClaude.account.custom_label)}
                        </div>
                        <div className="ml-2 flex items-center gap-2 shrink-0">
                            <div
                                className={`px-2.5 py-0.5 text-xs font-bold font-mono tabular-nums rounded-full shadow-xs border ${
                                    bestClaude.claudeWeekLow
                                        ? 'bg-amber-100 text-amber-800 border-amber-200 dark:bg-amber-500/20 dark:text-amber-300 dark:border-amber-500/40'
                                        : 'bg-cyan-100 text-cyan-800 border-cyan-200 dark:bg-cyan-500/20 dark:text-cyan-300 dark:border-cyan-500/40'
                                }`}
                                title={`Weekly ${bestClaude.clWeekly.pct}% | 5h ${bestClaude.cl5h.pct}% | Pace ${bestClaude.clWeekly.pace.toFixed(2)} | Score ${bestClaude.claudeScore.toFixed(2)}`}
                            >
                                {`${weeklyPrefix} ${bestClaude.clWeekly.pct}%`}
                            </div>
                            {onSwitch &&
                                (isClaudeCurrent ? (
                                    <span
                                        className="p-1.5 rounded-lg text-emerald-600 dark:text-emerald-400"
                                        title={t('dashboard.already_active_on_target', {
                                            target: currentTargetName,
                                            defaultValue: `当前已生效于 ${currentTargetName}`,
                                        })}
                                    >
                                        <Check className="w-3.5 h-3.5" aria-hidden="true" />
                                    </span>
                                ) : (
                                    <button
                                        type="button"
                                        onClick={() => onSwitch(bestClaude.account.id, targetIde)}
                                        className="p-1.5 rounded-lg text-gray-600 dark:text-gray-300 hover:text-blue-600 dark:hover:text-blue-400 hover:bg-white/80 dark:hover:bg-white/10 transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
                                        aria-label={t('dashboard.switch_this_to_target', {
                                            target: currentTargetName,
                                        })}
                                        title={t('dashboard.switch_this_to_target', {
                                            target: currentTargetName,
                                        })}
                                    >
                                        <ArrowRightLeft className="w-3.5 h-3.5" aria-hidden="true" />
                                    </button>
                                ))}
                        </div>
                    </div>
                )}

                {!bestGemini && !bestClaude && (
                    <div className="text-center py-4 text-gray-400 text-sm">
                        {t('accounts.no_data')}
                    </div>
                )}
            </div>

            {overallBest && onSwitch && (
                <div className="mt-auto pt-3">
                    {isCurrentAlreadyBest ? (
                        <button
                            type="button"
                            disabled
                            className="w-full px-3 py-2 bg-emerald-50 dark:bg-emerald-500/15 text-emerald-700 dark:text-emerald-300 border border-emerald-200 dark:border-emerald-500/30 text-xs font-semibold rounded-xl flex items-center justify-center gap-1.5 cursor-default"
                            title={`${overallBest.account.email} | Weekly ${overallBest.gemWeekly.pct}% | Pace ${overallBest.gemWeekly.pace.toFixed(2)} | Score ${overallBest.score.toFixed(2)}`}
                        >
                            <Check className="w-3.5 h-3.5" />
                            <span>
                                {t('dashboard.already_best_for_target', {
                                    target: currentTargetName,
                                    defaultValue: `当前已是 ${currentTargetName} 最佳账号`,
                                })}
                            </span>
                        </button>
                    ) : (
                        <button
                            type="button"
                            className="w-full px-3 py-2 bg-blue-600 hover:bg-blue-500 active:scale-[0.98] text-white text-xs font-semibold rounded-xl transition-all cursor-pointer shadow-md shadow-blue-900/30 dark:shadow-blue-950/50 flex items-center justify-center gap-1.5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-2"
                            title={`${overallBest.account.email} | Weekly ${overallBest.gemWeekly.pct}% | Pace ${overallBest.gemWeekly.pace.toFixed(2)} | Score ${overallBest.score.toFixed(2)}`}
                            onClick={() => onSwitch(overallBest.account.id, targetIde)}
                        >
                            <Zap className="w-3.5 h-3.5" />
                            <span>
                                {t('dashboard.switch_best_to_target', { target: currentTargetName })}
                            </span>
                        </button>
                    )}
                </div>
            )}
        </div>
    );
}

export default BestAccounts;
