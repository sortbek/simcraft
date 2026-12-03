'use client';

import { useCallback, useMemo, useState } from 'react';
import DpsHeroCard from '../results/DpsHeroCard';
import SimSetupView from '../results/SimSetup';
import Button from '../ui/Button';
import GearOverview from './GearOverview';
import TopGearRankings from './TopGearRankings';
import EncounterSummary from './EncounterSummary';
import { useEnchantInfo, useGemInfo, useItemInfo } from '../../lib/useItemInfo';
import { formatDpsExact } from '../../lib/format';
import { useLanguage } from '../../lib/i18n';
import { useRealmSlug } from '../../lib/realms';
import { useForeverSd } from '../forever/useForeverSd';
import { useWowheadTooltips, wowheadKeyFor } from '../../lib/useWowheadTooltips';
import type { GearItem } from './gearOverviewTypes';
import type { EnchantInfo, GemInfo, ItemInfo } from '../../lib/useItemInfo';
import type {
  GroupMode,
  ResultItem,
  TopGearResult,
  TopGearResultsProps,
} from './topGearResultsTypes';
import {
  buildBestGearSet,
  collectDowngradeSlots,
  collectEnchantIds,
  collectGemIds,
  collectItemQueries,
  collectUpgradeSlots,
  dedupeEncounterResults,
  diffGearSets,
  getCharacterRenderUrl,
} from './topGearResultsUtils';

export default function TopGearResults({
  metric,
  playerName,
  playerClass,
  playerRealm,
  playerRegion,
  baseDps,
  results,
  equippedGear,
  fightLength,
  desiredTargets,
  iterations,
  targetError,
  elapsedTime,
  backLink,
  setup,
  talents,
  sourceJobId,
}: TopGearResultsProps) {
  const { t } = useLanguage();
  const hasEncounterData = results.some((result) => result.items.some((item) => item.encounter));

  const activeResults = useMemo(() => {
    return dedupeEncounterResults(results, hasEncounterData);
  }, [results, hasEncounterData]);

  const maxDps = activeResults.length > 0 ? activeResults[0].dps : baseDps;
  const bestResult = activeResults.length > 0 ? activeResults[0] : null;

  const [groupMode, setGroupMode] = useState<GroupMode>(hasEncounterData ? 'slot' : 'rank');
  const [selectedResultName, setSelectedResultName] = useState<string | null>(null);
  const [compareResultName, setCompareResultName] = useState<string | null>(null);

  // Stable identity keeps ResultRow's memo effective across the (potentially long) list.
  const toggleCompareResult = useCallback((name: string) => {
    setCompareResultName((prev) => (prev === name ? null : name));
  }, []);

  const selectedResult = useMemo(() => {
    if (selectedResultName) {
      return activeResults.find((result) => result.name === selectedResultName) || bestResult;
    }
    return bestResult;
  }, [selectedResultName, activeResults, bestResult]);

  const bestGearSet = useMemo(() => {
    return buildBestGearSet(equippedGear, selectedResult);
  }, [equippedGear, selectedResult]);

  // The row the hero shows; its consumable swaps replace the base actor's.
  const heroResult = selectedResult && selectedResult.delta > 0 ? selectedResult : null;

  const upgradeSlots = useMemo(() => collectUpgradeSlots(selectedResult), [selectedResult]);
  const downgradeSlots = useMemo(() => collectDowngradeSlots(selectedResult), [selectedResult]);

  // A-vs-B compare: a row pinned via its "vs" button becomes the B side; the selected
  // row stays A. Meaningless when both are the same row, so treat that as not comparing.
  const compareResult = useMemo(() => {
    if (!compareResultName) return null;
    return activeResults.find((result) => result.name === compareResultName) || null;
  }, [compareResultName, activeResults]);
  const isComparing =
    !!compareResult && !!selectedResult && compareResult.name !== selectedResult.name;

  const compareGearSet = useMemo(
    () => (isComparing ? buildBestGearSet(equippedGear, compareResult) : {}),
    [isComparing, equippedGear, compareResult]
  );

  const allItemQueries = useMemo(() => {
    return collectItemQueries(results, equippedGear);
  }, [results, equippedGear]);
  const itemInfoMap = useItemInfo(allItemQueries);

  const allEnchantIds = useMemo(
    () => collectEnchantIds(results, equippedGear),
    [results, equippedGear]
  );
  const enchantInfoMap = useEnchantInfo(allEnchantIds);

  const allGemIds = useMemo(() => collectGemIds(results, equippedGear), [results, equippedGear]);
  const gemInfoMap = useGemInfo(allGemIds);

  const wowheadKey = useMemo(
    () => wowheadKeyFor({ item: itemInfoMap, enchant: enchantInfoMap, gem: gemInfoMap }),
    [itemInfoMap, enchantInfoMap, gemInfoMap]
  );
  useWowheadTooltips([wowheadKey]);

  // A Quick Sim re-run reports the Aug's own DPS, which can't confirm a group-DPS row.
  const verifyJobId = metric === 'raid_dps' ? undefined : sourceJobId;
  const hasGearOverview = equippedGear && Object.keys(equippedGear).length > 0;
  const characterRenderUrl = getCharacterRenderUrl(
    useRealmSlug(playerRealm),
    playerName,
    playerRegion,
    useForeverSd()[0]
  );

  return (
    <div className="space-y-6">
      <DpsHeroCard
        metric={metric}
        playerName={playerName}
        playerClass={playerClass}
        playerRealm={playerRealm}
        playerRegion={playerRegion}
        dps={heroResult ? heroResult.dps : baseDps}
        fightLength={fightLength}
        desiredTargets={desiredTargets}
        iterations={iterations}
        targetError={targetError}
        elapsedTime={elapsedTime}
        topAction={backLink}
        aside={setup && <SimSetupView setup={setup} swapped={heroResult?.consumables} />}
      >
        {heroResult ? (
          <div className="mt-3.5 inline-flex items-center gap-1.5 rounded-md bg-positive/10 px-3 py-1.5 text-positive">
            <span className="text-sm font-semibold tabular-nums">
              +{formatDpsExact(heroResult.delta, heroResult.dps)}
            </span>
            <span className="text-xs opacity-60">{t('gear.upgradeText')}</span>
          </div>
        ) : (
          <p className="mt-3.5 text-sm text-on-surface-variant">{t('gear.currentGearOptimal')}</p>
        )}
      </DpsHeroCard>

      {talents}

      {hasGearOverview &&
        (isComparing && selectedResult && compareResult ? (
          <CompareOverview
            selectedResult={selectedResult}
            compareResult={compareResult}
            selectedGearSet={bestGearSet}
            compareGearSet={compareGearSet}
            equippedGear={equippedGear}
            onClear={() => setCompareResultName(null)}
            itemInfoMap={itemInfoMap}
            enchantInfoMap={enchantInfoMap}
            gemInfoMap={gemInfoMap}
          />
        ) : (
          <GearOverview
            gear={bestGearSet}
            title={
              selectedResultName && selectedResultName !== bestResult?.name
                ? t('gear.selectedGear')
                : t('gear.bestGear')
            }
            characterRenderUrl={characterRenderUrl}
            upgradeSlots={upgradeSlots}
            downgradeSlots={downgradeSlots}
            itemInfoMap={itemInfoMap}
            enchantInfoMap={enchantInfoMap}
            gemInfoMap={gemInfoMap}
          />
        ))}

      {hasEncounterData && (
        <EncounterSummary
          results={activeResults}
          baseDps={baseDps}
          maxDps={maxDps}
          targetError={targetError}
          itemInfoMap={itemInfoMap}
          enchantInfoMap={enchantInfoMap}
          gemInfoMap={gemInfoMap}
          bestResultName={bestResult?.name}
          selectedResultName={selectedResultName}
          onSelectResult={setSelectedResultName}
          compareResultName={compareResultName}
          onCompareResult={toggleCompareResult}
          sourceJobId={verifyJobId}
        />
      )}

      <TopGearRankings
        results={activeResults}
        maxDps={maxDps}
        baseDps={baseDps}
        targetError={targetError}
        hasEncounterData={hasEncounterData}
        groupMode={groupMode}
        onGroupModeChange={setGroupMode}
        selectedResultName={selectedResultName}
        onSelectResult={setSelectedResultName}
        compareResultName={compareResultName}
        onCompareResult={toggleCompareResult}
        itemInfoMap={itemInfoMap}
        enchantInfoMap={enchantInfoMap}
        gemInfoMap={gemInfoMap}
        sourceJobId={verifyJobId}
      />
    </div>
  );
}

/** Side-by-side A-vs-B gear panels: selected result left, pinned compare target right.
 * Slots that differ between the two sets get the ring highlight — emerald on the
 * higher-DPS side, red on the lower. */
function CompareOverview({
  selectedResult,
  compareResult,
  selectedGearSet,
  compareGearSet,
  equippedGear,
  onClear,
  itemInfoMap,
  enchantInfoMap,
  gemInfoMap,
}: {
  selectedResult: TopGearResult;
  compareResult: TopGearResult;
  selectedGearSet: Record<string, GearItem>;
  compareGearSet: Record<string, GearItem>;
  equippedGear?: Record<string, ResultItem>;
  onClear: () => void;
  itemInfoMap: Record<number, ItemInfo>;
  enchantInfoMap: Record<number, EnchantInfo>;
  gemInfoMap: Record<number, GemInfo>;
}) {
  const { t } = useLanguage();
  const delta = selectedResult.dps - compareResult.dps;
  const deltaPct = compareResult.dps > 0 ? (delta / compareResult.dps) * 100 : 0;
  const selectedWins = delta >= 0;

  // Each panel rings only the disagreeing slots its OWN set changed vs equipped —
  // a slot the set kept stays unmarked even when the other side changed it (the
  // opposite panel's ring carries the disagreement). `shared` = both sets carry
  // the same change vs equipped.
  const { selectedDiffSlots, compareDiffSlots, sharedSlots } = useMemo(() => {
    const diff = diffGearSets(selectedGearSet, compareGearSet);
    const equippedSet = buildBestGearSet(equippedGear, null);
    const changedA = diffGearSets(selectedGearSet, equippedSet);
    const changedB = diffGearSets(compareGearSet, equippedSet);
    return {
      selectedDiffSlots: new Set([...changedA].filter((slot) => diff.has(slot))),
      compareDiffSlots: new Set([...changedB].filter((slot) => diff.has(slot))),
      sharedSlots: new Set([...changedA].filter((slot) => changedB.has(slot) && !diff.has(slot))),
    };
  }, [selectedGearSet, compareGearSet, equippedGear]);

  return (
    <div className="space-y-3">
      <div className="card flex items-center justify-between gap-3 px-4 py-3">
        <div className="flex min-w-0 flex-wrap items-center gap-2 text-[14px]">
          <span className="truncate font-semibold text-on-surface">{selectedResult.name}</span>
          <span className="shrink-0 text-[12px] uppercase tracking-wider text-outline">
            {t('gear.compareVs')}
          </span>
          <span className="truncate font-semibold text-info">{compareResult.name}</span>
          <span
            className={`shrink-0 font-mono text-[13px] tabular-nums ${
              delta > 0 ? 'text-positive' : delta < 0 ? 'text-negative' : 'text-outline'
            }`}
          >
            {delta > 0 ? '+' : ''}
            {formatDpsExact(delta, selectedResult.dps)} ({delta > 0 ? '+' : ''}
            {deltaPct.toFixed(2)}%)
          </span>
        </div>
        <div className="flex shrink-0 items-center gap-3">
          <div className="flex items-center gap-3 text-[11px] text-on-surface-variant/70">
            <span className="flex items-center gap-1">
              <span className="h-2 w-2 shrink-0 rounded-full bg-positive" />
              {t('gear.compareBetterSide')}
            </span>
            <span className="flex items-center gap-1">
              <span className="h-2 w-2 shrink-0 rounded-full bg-negative" />
              {t('gear.compareWorseSide')}
            </span>
            <span className="flex items-center gap-1">
              <span className="h-2 w-2 shrink-0 rounded-full bg-info" />
              {t('gear.compareSharedChange')}
            </span>
          </div>
          <Button variant="quiet" size="sm" onClick={onClear} className="shrink-0">
            {t('gear.compareClear')}
          </Button>
        </div>
      </div>
      <div className="grid gap-4 lg:grid-cols-2">
        <GearOverview
          gear={selectedGearSet}
          title={selectedResult.name}
          upgradeSlots={selectedWins ? selectedDiffSlots : undefined}
          downgradeSlots={selectedWins ? undefined : selectedDiffSlots}
          sharedSlots={sharedSlots}
          itemInfoMap={itemInfoMap}
          enchantInfoMap={enchantInfoMap}
          gemInfoMap={gemInfoMap}
        />
        <GearOverview
          gear={compareGearSet}
          title={compareResult.name}
          upgradeSlots={selectedWins ? undefined : compareDiffSlots}
          downgradeSlots={selectedWins ? compareDiffSlots : undefined}
          sharedSlots={sharedSlots}
          itemInfoMap={itemInfoMap}
          enchantInfoMap={enchantInfoMap}
          gemInfoMap={gemInfoMap}
        />
      </div>
    </div>
  );
}
