import { Segment } from '@/components/ui/segment'
import { useI18n } from '@/lib/i18n'

import {
  providerTabLabel,
  UNKNOWN_TIER_FILTER,
  type AccountSortKey,
  type AccountStatusFilter,
  type AccountTierOption,
  type ProviderTab,
} from '../lib'

export type StatusFilter = AccountStatusFilter | 'all'
export type TierFilter = string

interface AccountsFilterBarProps {
  statusFilter: StatusFilter
  onStatusChange: (v: StatusFilter) => void
  providerFilter: string
  onProviderChange: (v: string) => void
  providers: ProviderTab[]
  tierFilter: TierFilter
  onTierChange: (v: TierFilter) => void
  tiers: AccountTierOption[]
  showTierFilter: boolean
  sortKey: AccountSortKey
  onSortChange: (v: AccountSortKey) => void
  statusDisabled?: boolean
  hideFree?: boolean
  onHideFreeChange?: (v: boolean) => void
}

export function AccountsFilterBar({
  statusFilter,
  onStatusChange,
  providerFilter,
  onProviderChange,
  providers,
  tierFilter,
  onTierChange,
  tiers,
  showTierFilter,
  sortKey,
  onSortChange,
  statusDisabled = false,
  hideFree = false,
  onHideFreeChange,
}: AccountsFilterBarProps) {
  const { t } = useI18n()
  const statusOptions = [
    { value: 'all' as const, label: t('filter.statusAll') },
    { value: 'ok' as const, label: t('filter.statusOk') },
    { value: 'abnormal' as const, label: t('filter.statusAbnormal') },
    { value: 'cooling' as const, label: t('filter.statusCooling') },
    { value: 'exhausted' as const, label: t('filter.statusExhausted') },
    { value: 'disabled' as const, label: t('filter.statusDisabled') },
  ]
  const providerOptions = [
    { value: 'all', label: t('filter.providerAll') },
    ...providers.map((p) => ({ value: p.provider, label: `${providerTabLabel(p.provider)} (${p.count})` })),
  ]
  const tierOptions = [
    { value: 'all', label: t('filter.tierAll') },
    ...tiers.map(({ tier, count }) => ({
      value: tier ?? UNKNOWN_TIER_FILTER,
      label: `${tier ?? t('filter.tierUnknown')} (${count})`,
    })),
  ]
  const sortOptions: Array<{ value: AccountSortKey; label: string }> = [
    { value: 'issues_first', label: t('filter.sortIssuesFirst') },
    { value: 'concurrency_desc', label: t('filter.sortConcurrencyDesc') },
    { value: 'created_desc', label: t('filter.sortCreatedDesc') },
    { value: 'created_asc', label: t('filter.sortCreatedAsc') },
    { value: 'name', label: t('filter.sortName') },
    { value: 'rpm_desc', label: t('filter.sortRpmDesc') },
  ]

  return (
    <div className="grid grid-cols-2 gap-1.5 md:flex md:flex-wrap md:items-center md:gap-x-6 md:gap-y-3">
      <div className="order-3 flex min-w-0 flex-col gap-1.5 md:order-1 md:flex-row md:items-center md:gap-2">
        <span className="hidden text-xs font-medium text-muted-foreground md:block">{t('filter.status')}</span>
        <Segment options={statusOptions} value={statusFilter} onChange={onStatusChange} mobileSelect="always" disabled={statusDisabled} />
      </div>
      <div className="order-1 flex min-w-0 flex-col gap-1.5 md:order-2 md:flex-row md:items-center md:gap-2">
        <span className="hidden text-xs font-medium text-muted-foreground md:block">{t('filter.provider')}</span>
        <Segment options={providerOptions} value={providerFilter} onChange={onProviderChange} mobileSelect="always" />
      </div>
      {showTierFilter && tiers.length > 0 && (
        <div className="order-2 flex min-w-0 flex-col gap-1.5 md:order-3 md:flex-row md:items-center md:gap-2">
          <span className="hidden text-xs font-medium text-muted-foreground md:block">{t('filter.tier')}</span>
          <Segment options={tierOptions} value={tierFilter} onChange={onTierChange} mobileSelect="always" />
        </div>
      )}
      <div className="order-4 flex min-w-0 flex-col gap-1.5 md:flex-row md:items-center md:gap-2">
        <span className="hidden text-xs font-medium text-muted-foreground md:block">{t('filter.sort')}</span>
        <Segment options={sortOptions} value={sortKey} onChange={onSortChange} mobileSelect="always" />
      </div>
      {onHideFreeChange && (
        <label className="order-5 col-span-2 flex min-h-9 cursor-pointer items-center gap-2 text-sm md:col-span-1">
          <input
            type="checkbox"
            className="size-4 accent-primary"
            checked={hideFree}
            onChange={(event) => onHideFreeChange(event.target.checked)}
          />
          {t('filter.hideFree')}
        </label>
      )}
    </div>
  )
}
